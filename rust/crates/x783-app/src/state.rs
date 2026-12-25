//! Unified application controller wiring `x783-core`, `x783-cloud`, and Concept D Slint UI.
//!
//! Supports both real Cloud monitoring / account management (isolated via `RuntimePaths`)
//! and, in development builds, the simulated charger of `crate::sim` for UI review,
//! headless DPI verification, and live resource benchmarking without touching real credentials.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tokio::sync::mpsc;
use x783_ble::{
    AvailabilityProbe, BleEngine, BleEvent, BleRadio, BleTiming, BleWriteStage, LinkStats,
    ProbeResult, WinRtBleRadio, DEFAULT_WINDOW_S as BLE_PROBE_WINDOW_S,
};
use x783_cloud::{
    AccountChargerEntry, AccountEndedReason, AccountFlowCoordinator, AccountSessionManager,
    AuthBroker, AuthPurpose, BUILTIN_IDS, CloudEngine, CloudEvent, CloudTiming, GatewayClient,
    GatewayLinkOutcome, ManagedAccountApi, PreparedWallpaper, ReqwestTransport, StoredCloudSession,
    UploadStage, WallpaperAdjust, WallpaperFitMode, WriteOutcomeStage, account_chargers,
    as_screen, builtin_name, download_and_cache_preview_sync_write, load_source_image,
    pan_delta_to_source, prepare_wallpaper_fit, region_label, run_wallpaper_upload,
    upload_preflight,
};
use x783_core::setting_ops::{SettingKind, SettingValue};
use x783_core::app_core::{
    ChangeStage, Control,
    DisplayCoordinator, DisplayEffect, DisplayEvidence, DisplayTickContext, MonitoringStatus, TelemetryStore,
};
use x783_core::night;
use x783_core::brightness::{daily_window, parse_time};
use x783_core::night_summary::NightPlan;
use x783_core::clock_init::{ClockHold, RecentClockWrites};
use x783_core::config::{self, Settings, norm_address};
use x783_core::connection_log::LossCause;
use x783_core::connectivity::{self, BleProbeSnapshot, CloudHealth, P_OFFLINE};
use x783_core::display_trace::DisplayTrace;
use x783_core::dpapi::CloudSessionStore;
use x783_core::history::paused_from;
use x783_core::logsafe;
use x783_core::netpolicy;
use x783_core::transport::{
    QuietStatus,
    ConnState, RELEASE_ACTION, STOP_TIMEOUT_S, TransportBackend, TransportKind,
};
use x783_onboarding::{
    AccountContext, CloudTelemetry, GatewayCredentials, ProvisioningDir, ReqwestAccountHttp,
    ReqwestGatewayTransport, unconfirmed_in_account, verify_completion,
};
use x783_protocol::{PortIdentity, port_rating};
use zeroize::Zeroizing;

use crate::activity::ActivityLog;
use crate::appearance::{
    self, AppIconChoice, AppearanceSettings, ColourMapping, ColourTheme, ResolvedPalette,
    VizStyle, YAxisScaleMode, format_hex, is_valid_hex, mix_rgb, normalize_hex, parse_hex,
};
use crate::autostart::{AutostartOwner, inspect_owner, sync_autostart};
use crate::brand_icons::{TrayLoad, render_brand_icon_image, render_dynamic_tray_image};
use crate::buildinfo::{APP_NAME, APP_VERSION, RuntimePaths, SOURCE_DIGEST};
use crate::graphics::{
    ChartSample, PORT_COUNT, UiHealth, render_tft_backdrop,
    render_tft_from_rgb, rgb_image_to_slint_image,
};
use crate::power_viz::{
    AdaptiveScaleTracker, PowerVizInput, PowerVizOutput, is_in_planned_gap, render_port_sparkline,
    render_power_viz,
    render_theme_swatch,
};
use crate::power_viz::transport::TransportHistory;
use crate::setup::SetupFlowState;
use crate::win_platform::{Rgb, query_active_monitor};
use crate::{
    ChargerDisplayData,
    AccountDeviceData, AppTrayIcon, ColourSlotData, FullDashboardWindow,
    PortTileData, QuickFlyoutWindow, ThemeOptionData, ThemePaletteData, TransportLabelData, TransportMarkData,
    TrayMenuWindow,
};

pub const MODE_LABELS: [&str; 4] = [
    "Adaptive",
    "Thermal-Safe",
    "Priority C1",
    "Priority C1+C3",
];

/// Bring a list on screen up to date. Only changed rows are written, so an unchanged list costs no
/// layout and no repaint; assigning a new model would rebuild every element made from it.
fn update_rows<T: Clone + PartialEq + 'static>(shown: ModelRc<T>, rows: Vec<T>, replace: impl FnOnce(ModelRc<T>)) {
    if shown.row_count() != rows.len() {
        return replace(ModelRc::new(VecModel::from(rows)));
    }
    for (i, row) in rows.into_iter().enumerate() {
        if shown.row_data(i).as_ref() != Some(&row) {
            shown.set_row_data(i, row);
        }
    }
}

/// `45 s`, `12 min` or `3 h 05 min`.
fn short_duration(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s / 60),
        _ => format!("{} h {:02} min", s / 3600, s % 3600 / 60),
    }
}

pub fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[derive(Debug, Clone)]
pub enum PendingAuthAction {
    None,
    RefreshDevices,
    ReconnectCloud,
    UseCharger { address: String, name: String },
    UnbindDevice { serial: String, name: String },
    UploadWallpaper,
    VerifyJournal,
}

impl PendingAuthAction {
    pub fn context_label(&self) -> String {
        match self {
            Self::None => "Sign in to manage devices, wallpapers, or connect Cloud monitoring.".into(),
            Self::RefreshDevices => "Sign in to refresh the chargers in your UGREEN account.".into(),
            Self::ReconnectCloud => "Sign in once to reconnect your Cloud Monitoring Link.".into(),
            Self::UseCharger { name, .. } => format!("Sign in once to connect \"{name}\" via UGREEN Cloud."),
            Self::UnbindDevice { name, .. } => format!("Sign in to remove \"{name}\" from your UGREEN account."),
            Self::UploadWallpaper => "Sign in to upload your custom wallpaper to UGREEN Cloud.".into(),
            Self::VerifyJournal => "Sign in to verify your charger's previous setup status (read-only).".into(),
        }
    }
}

pub enum AsyncUiResult {
    SignInSuccess {
        region: String,
        chargers: Vec<AccountChargerEntry>,
        gateway: GatewayLinkOutcome,
        gateway_error: Option<String>,
        pending_action: PendingAuthAction,
    },
    SignInFailed {
        error: String,
    },
    DevicesRefreshed {
        chargers: Vec<AccountChargerEntry>,
        feedback: String,
    },
    DevicesRefreshFailed {
        error: String,
        unauthenticated: bool,
        interactive: bool,
    },
    AuthRequiredFor {
        action: PendingAuthAction,
        reason: String,
    },
    GatewayLinked {
        stored: Box<StoredCloudSession>,
        gateway: Arc<GatewayClient>,
        chargers: Vec<AccountChargerEntry>,
        target_addr: String,
        target_name: String,
        feedback: String,
    },
    UnbindFinished {
        feedback: String,
        refreshed_chargers: Option<Vec<AccountChargerEntry>>,
    },
    WallpaperUploadFinished {
        ok: bool,
        /// `Installed` or `Acknowledged`, or how far it came otherwise.
        stage: Option<UploadStage>,
        wid: String,
        md5_hex: String,
        stored_jpeg: Vec<u8>,
        duplicate_existing: bool,
        stage_text: String,
        error: String,
    },
    /// The account holds a custom wallpaper for this charger that the charger did not list.
    WallpaperReplaceQuestion,
    SetupMaterialFinished {
        feedback: String,
    },
    JournalVerifyFinished {
        feedback: String,
        still_pending: bool,
    },
    FeedbackOnly {
        feedback: String,
    },
}

pub fn build_onboarding_context(managed: &ManagedAccountApi) -> Result<AccountContext, String> {
    let sess = managed
        .session()
        .ok_or_else(|| "account session unavailable".to_string())?;
    let bare_tok = sess
        .token
        .strip_prefix("Bearer ")
        .unwrap_or(&sess.token)
        .to_string();
    let country = (!sess.country_code.is_empty()).then_some(sess.country_code.clone());
    let refresh = (!sess.refresh_token.is_empty()).then_some(sess.refresh_token.clone());
    Ok(AccountContext::new(
        managed.region().to_string(),
        country.clone(),
        "en-US",
        sess.user_id,
        bare_tok,
        sess.expires_at,
        country,
        refresh,
    ))
}

/// Strict single-active-transport owner (`CloudEngine` OR `BleEngine`, never both at once).
pub enum ActiveTransport {
    Cloud(Box<CloudEngine>),
    Bluetooth(Box<BleEngine>),
    #[cfg(simulator)]
    Simulated(Box<crate::sim::SimEngine>),
}

impl ActiveTransport {
    pub fn kind(&self) -> TransportKind {
        match self {
            #[cfg(simulator)]
            Self::Simulated(e) => e.kind(),
            Self::Cloud(_) => TransportKind::Cloud,
            Self::Bluetooth(_) => TransportKind::Bluetooth,
        }
    }

    pub fn as_backend(&self) -> &dyn TransportBackend {
        match self {
            #[cfg(simulator)]
            Self::Simulated(e) => e.as_ref(),
            Self::Cloud(c) => c.as_ref(),
            Self::Bluetooth(b) => b.as_ref(),
        }
    }

    pub fn as_backend_mut(&mut self) -> &mut dyn TransportBackend {
        match self {
            #[cfg(simulator)]
            Self::Simulated(e) => e.as_mut(),
            Self::Cloud(c) => c.as_mut(),
            Self::Bluetooth(b) => b.as_mut(),
        }
    }

    pub fn as_cloud(&self) -> Option<&CloudEngine> {
        match self {
            Self::Cloud(c) => Some(c),
            _ => None,
        }
    }

    pub fn as_cloud_mut(&mut self) -> Option<&mut CloudEngine> {
        match self {
            Self::Cloud(c) => Some(c),
            _ => None,
        }
    }
}

/// Read a picture file for the wallpaper sheet. Takes a moment for large ones, so not on the event loop.
pub fn load_picture(path: &std::path::Path) -> Result<image::RgbImage, String> {
    load_source_image(path).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WallpaperUploadState {
    Empty = 0,
    Ready = 1,
    Uploading = 2,
    /// The charger lists it among its wallpapers.
    Stored = 3,
    /// The charger reports it as its wallpaper.
    Applied = 4,
    /// In UGREEN Cloud. The charger has not listed it yet.
    Uploaded = 5,
    /// Asked for as the wallpaper, not confirmed yet.
    Requested = 6,
}

/// What an upload is about to replace on the charger, for the question before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaceQuestion {
    /// Custom wallpapers the charger lists. Empty if they are not known.
    pub ids: Vec<String>,
    /// One of them is the wallpaper in use; `None` if that is not known.
    pub active: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InventoryState {
    Unauthenticated = 0,
    Loading = 1,
    Loaded = 2,
    Empty = 3,
    Error = 4,
}

pub const INVENTORY_STALE_AFTER_S: u64 = 120;
pub const INVENTORY_ERROR_COOLDOWN_S: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TftCacheKey {
    pub wallpaper_id: String,
    pub brightness_pct: u8,
    pub screen_off: bool,
    pub has_state: bool,
}

mod diagnostics;
mod display_studio;
mod overview;
mod studio;

pub use display_studio::{sampling_estimate, wire_display_night};
#[cfg(simulator)]
mod simulation;

/// A window that can ask for confirmation of a charging mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Flyout,
    Dashboard,
}

pub struct AppController {
    inspector: overview::Inspector,
    /// What the transport strip in the flyout shows, and the length of its axis in logical pixels.
    flyout_strip: Option<(TransportHistory, f32)>,
    pub paths: RuntimePaths,
    pub rt: tokio::runtime::Runtime,
    pub settings: Settings,
    pub telemetry: TelemetryStore,
    pub display: DisplayCoordinator,
    pub clock_hold: ClockHold,
    pub recent_clock_writes: RecentClockWrites,
    pub trace: DisplayTrace,
    pub http_transport: Arc<dyn x783_cloud::HttpTransport>,
    pub ble_radio: Arc<dyn BleRadio>,
    pub accounts: Arc<AccountSessionManager>,
    pub auth_broker: Arc<AuthBroker>,
    pub transport: ActiveTransport,
    pub cloud_rx: Option<mpsc::UnboundedReceiver<CloudEvent>>,
    pub ble_rx: Option<mpsc::UnboundedReceiver<BleEvent>>,
    pub ble_probe: AvailabilityProbe,
    pub probe_tx: mpsc::UnboundedSender<ProbeResult>,
    pub probe_rx: mpsc::UnboundedReceiver<ProbeResult>,
    pub last_probe: Option<BleProbeSnapshot>,
    pub unreleased_ble_reason: String,
    pub ble_rssi: Option<i16>,
    pub last_ble_stats: LinkStats,
    pub async_tx: mpsc::UnboundedSender<AsyncUiResult>,
    pub async_rx: mpsc::UnboundedReceiver<AsyncUiResult>,
    pub started_at: Instant,

    // UI & Appearance state
    pub appearance: AppearanceSettings,
    pub y_scale_tracker: AdaptiveScaleTracker,
    pub y_scale_easing: bool,
    pub dark: bool,
    pub inspected_port: Option<usize>, // None = All ports / Total, Some(i) = isolated port
    pub editing_colour_slot: usize,    // 0 = Accent, 1..=8 = C1..DC
    pub appearance_feedback: String,
    /// Refreshed by [`Self::tick`]: why readings run or are suspended, and when they resume.
    pub monitoring: MonitoringStatus,
    /// Refreshed by [`Self::tick`]: requested / acknowledged / reported display state.
    pub evidence: DisplayEvidence,
    pub pinned: bool,
    pub flyout_open: bool,
    pub dashboard_open: bool,
    pub last_dashboard_tab: i32,
    pub history_window: i32, // 0=1m, 1=5m, 2=15m, 3=1h
    pub active_mode: i32,
    pub confirm_mode: i32,
    /// The window that asked the open confirmation question. Only that window shows it.
    confirm_surface: Surface,
    pub mode_busy: bool,
    pub mode_status_text: String,
    pub brightness_pct: u8,
    pub sleep_timer_min: u8,
    pub clock_enabled: bool,
    pub clock_24h: bool,
    pub clock_style: i32,
    pub active_wallpaper_id: String,
    pub stored_wallpapers: Vec<String>,
    pub ble_probe_busy: bool,
    pub ble_probe_result: String,
    pub account_busy: bool,
    pub account_feedback: String,
    /// What became of the last download or import of the setup component, for its own card.
    pub material_note: String,
    pub account_devices: Vec<AccountDeviceData>,
    pub inventory_state: InventoryState,
    pub inventory_inflight: bool,
    pub inventory_loaded_at: Option<Instant>,
    pub inventory_last_error_at: Option<Instant>,
    pub inventory_error: String,
    pub inventory_from_cache: bool,
    pub pending_auth_action: PendingAuthAction,
    pub signin_sheet_open: bool,
    pub signin_sheet_context: String,
    pub signin_sheet_busy: bool,
    pub signin_sheet_error: String,
    pub signin_prefill_region: Option<String>,
    pub signin_prefill_email: Option<String>,
    pub confirm_forget_account: bool,
    pub confirm_remove_local: bool,
    pub confirm_unbind_serial: String,
    pub confirm_unbind_name: String,
    pub pending_journal_banner: bool,
    pub recovery_busy: bool,
    pub wp_panel_open: bool,
    pub wp_source_path: Option<PathBuf>,
    pub wp_source_name: String,
    pub wp_source_image: Option<Arc<image::RgbImage>>,
    pub wp_adjust: WallpaperAdjust,
    pub wp_fit_mode: WallpaperFitMode,
    pub wp_clock_preview: bool,
    pub wp_prepared: Option<PreparedWallpaper>,
    pub wp_preview_image: Option<slint::Image>,
    pub wp_keep_under_64k: bool,
    pub wp_busy: bool,
    pub wp_upload_state: WallpaperUploadState,
    pub wp_stage_text: String,
    pub wp_error_text: String,
    pub wp_last_uploaded_id: String,
    pub wp_last_uploaded_md5: String,
    pub wp_duplicate_detected: bool,
    pub wp_replace: Option<ReplaceQuestion>,
    pub wallpaper_thumbs: HashMap<String, Option<slint::Image>>,
    pub wallpaper_screen_rgb: HashMap<String, Option<image::RgbImage>>,
    pub setup: SetupFlowState,
    pub activity: ActivityLog,
    pub last_tray_icon_key: Option<(i32, UiHealth, TrayLoad, u32)>,
    /// Header icon of the Dashboard and of the Flyout, which have different sizes
    pub cached_brand_icons: [Option<((AppIconChoice, u32), slint::Image)>; 2],
    /// What the previews of the open Appearance page were drawn from.
    studio_drawn: Option<studio::Drawn>,
    pub cached_theme_options: Option<(bool, Vec<ThemeOptionData>)>,
    cached_palette_swatches: Option<(bool, Vec<slint::Image>)>,
    /// Key and whether the real wallpaper was available for the cached picture.
    pub last_tft_cache: Option<(TftCacheKey, bool)>,
    pub cached_tft: Option<slint::Image>,
    display_page: display_studio::DisplayPage,
    /// When the time zone of Windows was looked at last.
    zone_checked_at: f64,

    /// The real charger's state while a simulation runs.
    #[cfg(simulator)]
    real_state: Option<Box<simulation::RealState>>,
    /// Why the last simulation request was refused, for the System tab.
    pub simulation_notice: String,
}

impl AppController {
    pub fn new(paths: RuntimePaths, dark_override: Option<bool>) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("x783-async")
            .build()
            .expect("tokio runtime");

        let _ = std::fs::create_dir_all(&paths.settings_dir);
        let _ = std::fs::create_dir_all(&paths.local_dir);
        let mut settings = config::load(&paths.settings_dir);
        let mut appearance = appearance::load(&paths.settings_dir);
        if let Some(d) = dark_override {
            appearance.dark = d;
        }
        let dark = appearance.dark;
        if !paths.use_production && settings.csv_dir == x783_core::config::default_csv_dir() {
            settings.csv_dir = paths.csv_default_dir.to_string_lossy().into_owned();
        }
        // Offline gate: Cloud allowed ONLY in Cloud transport mode.
        netpolicy::set_cloud_allowed(settings.transport == "cloud");

        let http_transport: Arc<dyn x783_cloud::HttpTransport> =
            Arc::new(ReqwestTransport::new().expect("reqwest rustls transport"));
        let ble_radio: Arc<dyn BleRadio> = Arc::new(WinRtBleRadio::new());
        let accounts = AccountSessionManager::new(&paths.settings_dir, http_transport.clone());
        let auth_broker = AuthBroker::new(accounts.clone());
        let recent_clock_writes = RecentClockWrites::new();
        let initial_kind = TransportKind::from_setting(&settings.transport);
        let pending_journal_banner = ProvisioningDir::new(&paths.provisioning_dir).unconfirmed_setup(None);

        let (transport, cloud_rx, ble_rx) = Self::build_transport_engine(
            initial_kind,
            rt.handle().clone(),
            &paths,
            &settings,
            http_transport.clone(),
            ble_radio.clone(),
            accounts.clone(),
            recent_clock_writes.clone(),
        );

        let now = now_epoch_s();
        let telemetry = TelemetryStore::new(settings.acquisition(), 0.0);
        let mut display = DisplayCoordinator::new(&settings, now);
        let monitoring =
            display.monitoring_status(now, ConnState::Disconnected, &QuietStatus::default(), &settings);
        let evidence = display.display_evidence(now);
        let clock_hold = ClockHold::for_local_dir(&paths.local_dir);
        let log_dir = paths.log_dir();
        let trace = DisplayTrace::new(log_dir.clone());
        let ble_probe = AvailabilityProbe::new(rt.handle().clone(), ble_radio.clone());
        let (probe_tx, probe_rx) = mpsc::unbounded_channel();
        let (async_tx, async_rx) = mpsc::unbounded_channel();

        let history_window = match settings.graph_window_s {
            60 => 0,
            300 => 1,
            900 => 2,
            3600 => 3,
            _ => 1,
        };

        let mut ctrl = Self {
            paths,
            rt,
            settings,
            telemetry,
            display,
            clock_hold,
            recent_clock_writes,
            trace,
            http_transport,
            ble_radio,
            accounts,
            auth_broker,
            transport,
            cloud_rx,
            ble_rx,
            ble_probe,
            probe_tx,
            probe_rx,
            last_probe: None,
            unreleased_ble_reason: String::new(),
            ble_rssi: None,
            last_ble_stats: LinkStats::default(),
            async_tx,
            async_rx,
            started_at: Instant::now(),
            appearance,
            y_scale_tracker: AdaptiveScaleTracker::default(),
            y_scale_easing: false,
            dark,
            inspected_port: None,
            editing_colour_slot: 0,
            appearance_feedback: String::new(),
            inspector: overview::Inspector::default(),
            flyout_strip: None,
            monitoring,
            evidence,
            pinned: false,
            flyout_open: false,
            dashboard_open: false,
            last_dashboard_tab: 0,
            history_window,
            active_mode: 0,
            confirm_mode: -1,
            confirm_surface: Surface::Dashboard,
            mode_busy: false,
            mode_status_text: "Not read yet".into(),
            brightness_pct: 80,
            sleep_timer_min: 5,
            clock_enabled: true,
            clock_24h: true,
            clock_style: 0,
            active_wallpaper_id: "FCA4BD".into(),
            stored_wallpapers: BUILTIN_IDS.iter().map(|s| (*s).to_string()).collect(),
            ble_probe_busy: false,
            ble_probe_result: String::new(),
            account_busy: false,
            account_feedback: String::new(),
            material_note: String::new(),
            account_devices: Vec::new(),
            inventory_state: InventoryState::Unauthenticated,
            inventory_inflight: false,
            inventory_loaded_at: None,
            inventory_last_error_at: None,
            inventory_error: String::new(),
            inventory_from_cache: false,
            pending_auth_action: PendingAuthAction::None,
            signin_sheet_open: false,
            signin_sheet_context: PendingAuthAction::None.context_label(),
            signin_sheet_busy: false,
            signin_sheet_error: String::new(),
            signin_prefill_region: None,
            signin_prefill_email: None,
            confirm_forget_account: false,
            confirm_remove_local: false,
            confirm_unbind_serial: String::new(),
            confirm_unbind_name: String::new(),
            pending_journal_banner,
            recovery_busy: false,
            wp_panel_open: false,
            wp_source_path: None,
            wp_source_name: "No image chosen".into(),
            wp_source_image: None,
            wp_adjust: WallpaperAdjust::default(),
            wp_fit_mode: WallpaperFitMode::Fill,
            wp_clock_preview: true,
            wp_prepared: None,
            wp_preview_image: None,
            wp_keep_under_64k: true,
            wp_busy: false,
            wp_upload_state: WallpaperUploadState::Empty,
            wp_stage_text: String::new(),
            wp_error_text: String::new(),
            wp_last_uploaded_id: String::new(),
            wp_last_uploaded_md5: String::new(),
            wp_duplicate_detected: false,
            wp_replace: None,
            wallpaper_thumbs: HashMap::new(),
            wallpaper_screen_rgb: HashMap::new(),
            setup: SetupFlowState::new(),
            activity: ActivityLog::new(Some(log_dir)),
            last_tray_icon_key: None,
            cached_brand_icons: [None, None],
            studio_drawn: None,
            cached_theme_options: None,
            cached_palette_swatches: None,
            last_tft_cache: None,
            cached_tft: None,
            display_page: display_studio::DisplayPage::default(),
            zone_checked_at: 0.0,
            #[cfg(simulator)]
            real_state: None,
            simulation_notice: String::new(),
        };

        ctrl.hydrate_cached_inventory();
        // The preference survives restarts, so the writer has to be started here as well.
        ctrl.apply_csv_preference();
        ctrl.push_log(format!("APP {APP_VERSION} started"));
        ctrl
    }

    #[allow(clippy::too_many_arguments)]
    fn build_transport_engine(
        kind: TransportKind,
        rt: tokio::runtime::Handle,
        paths: &RuntimePaths,
        settings: &Settings,
        http_transport: Arc<dyn x783_cloud::HttpTransport>,
        ble_radio: Arc<dyn BleRadio>,
        accounts: Arc<AccountSessionManager>,
        recent_clock_writes: RecentClockWrites,
    ) -> (
        ActiveTransport,
        Option<mpsc::UnboundedReceiver<CloudEvent>>,
        Option<mpsc::UnboundedReceiver<BleEvent>>,
    ) {
        let target_addr = settings.active_data.address.clone();
        match kind {
            TransportKind::Cloud => {
                let (mut cloud, rx) = CloudEngine::new(
                    rt,
                    &paths.settings_dir,
                    http_transport,
                    Some(accounts),
                    target_addr,
                    CloudTiming::default(),
                );
                cloud.set_poll_interval(settings.cloud_poll_interval);
                cloud.set_auto_reconnect(settings.auto_reconnect);
                cloud.set_cloud_mode_control_enabled(settings.cloud_mode_control_enabled);
                cloud.start();
                (ActiveTransport::Cloud(Box::new(cloud)), Some(rx), None)
            }
            TransportKind::Bluetooth => {
                let trusted = settings
                    .active()
                    .is_some_and(|p| p.identity.is_some() || !p.data.address.is_empty());
                let timing = BleTiming {
                    poll_interval_s: settings.poll_interval,
                    discovery_timeout_s: settings.discovery_timeout,
                    ..BleTiming::default()
                };
                let (mut ble, rx) = BleEngine::new(
                    rt,
                    &paths.local_dir,
                    ble_radio,
                    target_addr,
                    trusted,
                    recent_clock_writes,
                    timing,
                );
                ble.set_poll_interval(settings.poll_interval);
                ble.set_auto_reconnect(settings.auto_reconnect);
                ble.set_mode_control_enabled(settings.mode_control_enabled);
                ble.start();
                (ActiveTransport::Bluetooth(Box::new(ble)), None, Some(rx))
            }
        }
    }

    pub fn save_settings(&mut self) {
        // Simulated settings never reach the disk; the real ones are kept aside unchanged.
        if self.simulated() {
            return;
        }
        self.settings.store_active();
        let _ = config::save(&self.settings, &self.paths.settings_dir);
    }

    pub fn push_log(&mut self, line: impl Into<String>) {
        let now = self.now();
        self.activity.push(&line.into(), now);
    }

    /// Wall clock of the data on display.
    pub fn now(&self) -> f64 {
        #[cfg(simulator)]
        if let Some(e) = self.simulation() {
            return e.now();
        }
        now_epoch_s()
    }

    /// The active transport is the development simulator, so no charger can be reached.
    pub fn simulated(&self) -> bool {
        #[cfg(simulator)]
        return self.simulation().is_some();
        #[cfg(not(simulator))]
        false
    }

    fn data_source_text(&self) -> String {
        #[cfg(simulator)]
        if let Some(e) = self.simulation() {
            return format!(
                "SIMULATED, {} at {:.0}x; simulated screen {}, {} requests",
                e.scenario.label(),
                e.speed,
                if e.screen_lit() { "lit" } else { "dark" },
                e.charger_requests
            );
        }
        "charger".into()
    }

    pub fn is_cloud_mode(&self) -> bool {
        self.settings.transport == "cloud"
    }

    pub fn mode_write_allowed(&self) -> bool {
        if self.is_cloud_mode() {
            self.settings.cloud_mode_control_enabled
        } else {
            self.settings.mode_control_enabled
        }
    }

    pub fn busy_reason(&self) -> Option<String> {
        if self.mode_busy {
            return Some("a charging mode change is in progress".into());
        }
        if self.transport.as_backend().clock_sync_busy() {
            return Some("a charger clock sync is in progress".into());
        }
        if self.transport.as_backend().reset_inflight() {
            return Some("a reset operation is in flight".into());
        }
        if self.ble_probe_busy || self.ble_probe.is_busy() {
            return Some("a passive Bluetooth availability check is running".into());
        }
        if self.display.setting_ops.busy() {
            return Some("a display setting write is in progress".into());
        }
        if self.wp_busy {
            return Some("a custom wallpaper upload is in progress".into());
        }
        if self.setup.provisioning_locked {
            return Some("first-time charger provisioning is in progress".into());
        }
        None
    }

    pub fn try_autoconnect(&mut self) {
        if !self.settings.auto_connect || self.simulated() {
            return;
        }
        if self.is_cloud_mode() {
            if self.transport.as_backend().has_session() {
                netpolicy::set_cloud_allowed(true);
                self.connect_backend();
            }
        } else if !self.settings.active_data.address.is_empty() {
            netpolicy::set_cloud_allowed(false);
            self.connect_backend();
        }
    }

    /// Connect with the night hint already set: the engine decides on its first online status,
    /// before the next 1 Hz tick, whether to hold back routine queries.
    fn connect_backend(&mut self) {
        let ctx = self.display_tick_ctx(self.now());
        let expected = self.display.night_pause_expected(&ctx, &self.settings);
        let backend = self.transport.as_backend_mut();
        backend.expect_quiet(expected);
        backend.connect();
    }

    /// Single entry point for connection state: telemetry AND the display schedules must see it.
    /// Without the second half both schedule controllers stay "not connected" and never write.
    fn on_conn_state(&mut self, state: ConnState, detail: &str, mono: f64, now: f64) {
        self.telemetry.on_status(state, detail, mono, now);
        let ctx = self.display_tick_ctx(now);
        let last = self.telemetry.last_state.clone();
        let effects = self.display.on_connection(&ctx, last.as_ref());
        self.apply_display_effects(effects);
        self.show_requested_display();
    }

    /// Routine readings are suspended right now (Stay dark, or between two samples).
    pub fn readings_suspended(&self) -> bool {
        match self.display.quiet_mode.as_deref() {
            None => false,
            Some(night::BLE_SAMPLE) => !self.transport.as_backend().quiet_status().burst,
            Some(_) => true,
        }
    }

    fn refresh_monitoring_status(&mut self, now: f64) {
        let quiet = self.transport.as_backend().quiet_status();
        self.monitoring =
            self.display
                .monitoring_status(now, self.telemetry.conn_state, &quiet, &self.settings);
        self.evidence = self.display.display_evidence(now);
    }

    /// `Stay dark until 06:30` / `Next sample 23:10`, for compact surfaces.
    fn suspended_short_text(&self) -> String {
        let at = self
            .monitoring
            .resume_at
            .map(|t| self.display.night.format_time(t, self.now()));
        match (self.monitoring.policy.as_str(), at) {
            (night::BLE_SAMPLE, Some(t)) => format!("Next sample {t}"),
            (night::BLE_SAMPLE, None) => "Periodic sampling".into(),
            (_, Some(t)) => format!("Paused until {t}"),
            (_, None) => "Readings paused".into(),
        }
    }

    fn apply_csv_preference(&mut self) {
        let tag = self
            .settings
            .active()
            .map(|p| p.csv_tag.clone())
            .unwrap_or_default();
        let _ = self.telemetry.apply_csv_setting(
            self.settings.csv_enabled,
            &self.settings.csv_dir,
            &tag,
        );
    }

    pub fn hold_ble_polling(&mut self, seconds: f64) {
        if !self.is_cloud_mode() {
            self.transport.as_backend_mut().hold_polling(seconds);
        }
    }

    pub fn wake_status_line(&self) -> String {
        let qs = self.transport.as_backend().quiet_status();
        let pause_left = self.transport.as_backend().polling_hold_left().round() as u64;
        format!(
            "ok trace={} file=- transport={} state={} pause_left={} quiet={} burst={}",
            if self.trace.active() { "on" } else { "off" },
            self.settings.transport,
            self.telemetry.conn_state.as_str(),
            pause_left,
            self.display.quiet_mode.as_deref().unwrap_or("-"),
            if qs.burst { 1 } else { 0 },
        )
    }

    pub fn has_device_state(&self) -> bool {
        self.telemetry.last_state.is_some()
    }

    pub fn autostart_editable(&self) -> bool {
        self.paths.build_kind.is_production() && !self.paths.custom_settings_dir
    }

    pub fn ui_health(&self) -> UiHealth {
        if self.is_cloud_mode()
            && self
                .cloud_health()
                .as_ref()
                .and_then(|h| h.problem.as_ref())
                .is_some_and(|p| p.kind == P_OFFLINE)
        {
            return UiHealth::Unavailable;
        }
        match self.telemetry.conn_state {
            ConnState::Discovering | ConnState::Connecting | ConnState::Reconnecting => {
                return UiHealth::Connecting;
            }
            ConnState::Disconnected => return UiHealth::Disconnected,
            ConnState::Connected => {}
        }
        if self.readings_suspended() {
            return UiHealth::Paused;
        }
        let now = self.now();
        let stale_after = if self.is_cloud_mode() {
            (self.settings.cloud_poll_interval * 3.0).max(35.0)
        } else {
            (self.settings.poll_interval * 4.0).max(12.0)
        };
        match &self.telemetry.last_ports {
            Some(snap) if now - snap.timestamp <= stale_after => UiHealth::Live,
            // First seconds of a sample burst: the previous sample is old by design, not late.
            Some(_) if self.display.monitoring_paused() => UiHealth::Paused,
            Some(_) => UiHealth::Stale,
            None => UiHealth::Connecting,
        }
    }

    /// 1 Hz UI/engine pump: drains Cloud events, async UI results, ticks DisplayCoordinator.
    pub fn tick(&mut self) {
        #[cfg(simulator)]
        if self.simulated() {
            self.advance_simulation();
            return;
        }
        self.pump(now_epoch_s());
    }

    fn pump(&mut self, now: f64) {
        let mono = self.started_at.elapsed().as_secs_f64();

        // Check wall-clock sleep/resume gap fallback (>30 s)
        if let Some(gap) = self.telemetry.check_resume_gap(now)
            && gap > 0.0
        {
            self.on_system_resume("wall-clock jump detected");
        }

        let plan = self.night_plan(now);
        self.telemetry.night.tick(now, &plan);
        // Windows may have moved to another time zone
        if now - self.zone_checked_at >= 60.0 || now < self.zone_checked_at {
            self.zone_checked_at = now;
            if self.display.follow_system_zone() {
                self.push_log(format!("TIME ZONE of Windows is now {}", self.display.brightness.zone.name));
            }
        }

        // Drain async CloudEngine events (when Cloud transport is active)
        let mut cloud_events = Vec::new();
        if let Some(ref mut rx) = self.cloud_rx {
            while let Ok(ev) = rx.try_recv() {
                cloud_events.push(ev);
            }
        }
        for ev in cloud_events {
            match ev {
                CloudEvent::StateChanged { state, detail } => {
                    self.push_log(format!("STATE {} · {detail}", state.as_str()));
                    self.on_conn_state(state, &detail, mono, now);
                }
                CloudEvent::DeviceState(st) => {
                    self.apply_device_state(st, now);
                }
                CloudEvent::PortSnapshot { snapshot, .. } => {
                    // Any quiet policy: the gap after this reading is planned, not lost data.
                    let paused = self.display.monitoring_paused();
                    let _ = self.telemetry.on_ports(snapshot, paused);
                }
                CloudEvent::WriteOutcome {
                    kind,
                    stage,
                    detail,
                } => {
                    self.apply_write_outcome(&kind, stage.as_str(), stage == WriteOutcomeStage::Applying, &detail, now);
                }
                CloudEvent::ClockInit(rec) => {
                    self.push_log(format!("CLOCK SET 06 [{}] {}", rec.status, rec.detail));
                    let (_, effects) = self.display.on_clock_init(rec, &mut self.settings);
                    self.apply_display_effects(effects);
                }
                CloudEvent::FrameLog(line) if line.starts_with("RX AA 06") => {
                    if let Some(snap) = &self.telemetry.last_ports {
                        self.push_log(format!("{line}  {:.1} W", snap.total_watts));
                    } else {
                        self.push_log(line);
                    }
                }
                CloudEvent::Diagnostic(line) | CloudEvent::FrameLog(line) => {
                    self.push_log(line);
                }
                CloudEvent::SessionChanged { .. } => {}
            }
        }

        // Drain async BleEngine events (when Bluetooth transport is active)
        let mut ble_events = Vec::new();
        if let Some(ref mut rx) = self.ble_rx {
            while let Ok(ev) = rx.try_recv() {
                ble_events.push(ev);
            }
        }
        for ev in ble_events {
            match ev {
                BleEvent::StateChanged { state, detail } => {
                    if state != ConnState::Connected {
                        self.ble_rssi = None;
                    }
                    self.push_log(format!("BLE {} · {detail}", state.as_str()));
                    self.on_conn_state(state, &detail, mono, now);
                }
                BleEvent::DeviceState(st) => {
                    self.apply_device_state(st, now);
                }
                BleEvent::PortSnapshot { snapshot, .. } => {
                    // Any quiet policy: the gap after this reading is planned, not lost data.
                    let paused = self.display.monitoring_paused();
                    let _ = self.telemetry.on_ports(snapshot, paused);
                }
                BleEvent::Rssi { rssi, .. } => {
                    self.ble_rssi = Some(rssi);
                }
                BleEvent::WriteOutcome {
                    kind,
                    stage,
                    detail,
                } => {
                    self.apply_write_outcome(&kind, stage.as_str(), stage == BleWriteStage::Applying, &detail, now);
                }
                BleEvent::ClockInit(rec) => {
                    self.push_log(format!("BLE CLOCK SET 06 [{}] {}", rec.status, rec.detail));
                    let (_, effects) = self.display.on_clock_init(rec, &mut self.settings);
                    self.apply_display_effects(effects);
                }
                BleEvent::BrightnessReport { level, ts } => {
                    self.brightness_pct = level;
                    let effects = self.display.on_brightness_report(level, ts, &mut self.settings);
                    self.apply_display_effects(effects);
                    self.push_log(format!("BLE RX EE 01 · charger brightness {level}%"));
                }
                BleEvent::PictureStatus { ok, .. } => {
                    self.push_log(format!("BLE RX EE 07 · picture status ok={ok}"));
                }
                BleEvent::FrameLog {
                    dir,
                    raw_hex,
                    note,
                    ts,
                } => {
                    self.trace.frame(dir, &raw_hex, &note, ts, "bluetooth");
                    self.push_log(format!("BLE {} · {note}", dir.to_ascii_uppercase()));
                }
                BleEvent::Diagnostic(line) => {
                    self.push_log(line);
                }
                BleEvent::Stats(stats) => {
                    self.last_ble_stats = stats;
                }
            }
        }

        // Drain passive BLE availability probe results
        while let Ok(res) = self.probe_rx.try_recv() {
            self.ble_probe_busy = false;
            self.ble_probe_result = match res.outcome.as_str() {
                "found" => match res.rssi {
                    Some(r) => format!("Found nearby · {r} dBm · listen-only passive advert"),
                    None => "Found nearby · listen-only passive advert".into(),
                },
                "not_found" => format!(
                    "Not detected in {:.0} s ({} other devices heard)",
                    res.window_s, res.others_heard
                ),
                "adapter" => format!("Bluetooth unavailable · {}", res.detail),
                "cancelled" => "Passive Bluetooth check cancelled".into(),
                _ => format!("Passive check error · {}", res.detail),
            };
            self.push_log(format!("BLE PROBE: {}", self.ble_probe_result));
            self.last_probe = Some(res.to_snapshot());
        }

        // Bluetooth watchdog (matches `TelemetryStore::check_bluetooth_watchdog`)
        if !self.is_cloud_mode()
            && !self.simulated()
            && let Some(alert) = self.telemetry.check_bluetooth_watchdog(
                false,
                self.settings.discovery_timeout,
                self.settings.auto_reconnect,
                mono,
            )
        {
            self.push_log(format!("BLE WATCHDOG: {}", alert.detail));
            self.transport.as_backend_mut().disconnect(None);
            self.on_conn_state(ConnState::Disconnected, &alert.detail, mono, now);
            if alert.reconnect {
                self.connect_backend();
            }
        }

        // Drain background AuthBroker / device / wallpaper / recovery task results
        let mut async_results = Vec::new();
        while let Ok(res) = self.async_rx.try_recv() {
            async_results.push(res);
        }
        for res in async_results {
            self.handle_async_result(res);
        }
        self.drain_setup_events();

        // Tick DisplayCoordinator schedules & keep real planned Stay Dark gap ranges synced
        let ctx = self.display_tick_ctx(now);
        let last_st = self.telemetry.last_state.clone();
        let effects = self.display.tick(&ctx, &mut self.settings, last_st.as_ref());
        self.apply_display_effects(effects);
        for event in self.display.take_events() {
            self.telemetry.night.on_event(event);
        }
        self.sync_planned_gap_tracking(now);
        self.refresh_monitoring_status(now);
        self.show_requested_display();
    }

    fn apply_device_state(&mut self, st: x783_protocol::StateSnapshot, now: f64) {
        self.mirror_device_state(&st);
        let effects = self.display.on_state(&st, &mut self.settings, now);
        self.telemetry.on_state(st);
        self.apply_display_effects(effects);
        self.show_requested_display();
    }

    /// Show the charger's last reported display settings, with a change that is still under way on top.
    /// A change that was refused or given up disappears from the controls by itself.
    fn show_requested_display(&mut self) {
        let Some(mut st) = self.telemetry.last_state.clone() else { return };
        let ops = &self.display.setting_ops;
        st.screensaver = ops.overlay(st.screensaver.as_ref());
        st.sleep_time = ops.overlay_timer(st.sleep_time);
        let brightness = &self.display.brightness;
        st.brightness = brightness.pending_manual().or(brightness.device_level).or(st.brightness);
        self.mirror_display_settings(&st);
        self.sync_wallpaper_upload();
    }

    /// Copy the charger's reported settings to the fields the UI shows.
    fn mirror_device_state(&mut self, st: &x783_protocol::StateSnapshot) {
        self.mirror_display_settings(st);
        if let Some(ss) = st.screensaver.as_ref().filter(|ss| !ss.stored.is_empty()) {
            self.stored_wallpapers = ss.stored.clone();
        }
        self.active_mode = match st.mode_code {
            0x00 => 0,
            0x01 => 1,
            0x03 => {
                let mask = st.mode_block.get(1).copied().unwrap_or(0);
                if mask == 0x05 { 3 } else { 2 }
            }
            _ => self.active_mode,
        };
        self.mode_status_text = format!("Verified · {}", st.mode_label);
    }

    fn mirror_display_settings(&mut self, st: &x783_protocol::StateSnapshot) {
        if let Some(b) = st.brightness {
            self.brightness_pct = b;
        }
        if let Some(t) = st.sleep_time {
            self.sleep_timer_min = t;
        }
        if let Some(ref ss) = st.screensaver {
            self.clock_enabled = ss.enabled;
            self.clock_24h = ss.time_24h;
            self.clock_style = i32::from(ss.clock_style);
            if !ss.wallpaper.is_empty() && ss.wallpaper != "FFFFFF" {
                self.active_wallpaper_id = ss.wallpaper.clone();
            }
        }
    }

    fn apply_write_outcome(
        &mut self,
        kind: &str,
        stage_str: &str,
        applying: bool,
        detail: &str,
        now: f64,
    ) {
        self.push_log(format!("WRITE {kind} [{stage_str}] {detail}"));
        if kind == "mode" {
            self.mode_busy = applying;
            self.mode_status_text = match stage_str {
                "applying" => format!("Applying… ({detail})"),
                "confirmed" => format!(
                    "Verified · {}",
                    MODE_LABELS[self.active_mode.clamp(0, 3) as usize]
                ),
                "failed" => format!("Failed · {detail}"),
                "unknown" => "Uncertain (not resent)".into(),
                "busy" => "Busy".into(),
                _ => detail.to_string(),
            };
        } else if kind == "brightness" {
            let ctx = self.display_tick_ctx(now);
            let last = self.telemetry.last_state.clone();
            // The result belongs to the level that was sent, not to the one on display: a wrong
            // level here would make the next read-back look like an external change.
            let level = self
                .display
                .brightness
                .in_flight
                .map(|(sent, _)| sent)
                .or_else(|| self.display.open_brightness())
                .unwrap_or(self.brightness_pct);
            let effects = self.display.on_brightness_result(
                level,
                stage_str,
                detail,
                &ctx,
                &mut self.settings,
                last.as_ref(),
            );
            self.apply_display_effects(effects);
        } else {
            let ctx = self.display_tick_ctx(now);
            let last = self.telemetry.last_state.clone();
            let effects = self.display.on_display_result(
                kind,
                stage_str,
                detail,
                &ctx,
                &mut self.settings,
                last.as_ref(),
            );
            self.apply_display_effects(effects);
        }
        self.show_requested_display();
    }

    pub fn on_system_resume(&mut self, reason: &str) {
        let now = self.now();
        if !self.telemetry.mark_resume(now) {
            return;
        }
        self.push_log(format!("RESUME: {reason}"));
        self.display.resync(now);
        let ctx = self.display_tick_ctx(now);
        let last_st = self.telemetry.last_state.clone();
        let effects = self.display.tick(&ctx, &mut self.settings, last_st.as_ref());
        self.apply_display_effects(effects);
        if let Some(cloud) = self.transport.as_cloud_mut() {
            if cloud.state() != ConnState::Disconnected {
                cloud.wake();
            } else if self.settings.auto_connect && cloud.has_session() {
                cloud.connect();
            }
        } else if self.settings.auto_connect
            && self.transport.as_backend().state() == ConnState::Disconnected
            && !self.settings.active_data.address.is_empty()
            && !self.simulated()
        {
            self.transport.as_backend_mut().connect();
        }
    }

    fn display_tick_ctx(&self, now: f64) -> DisplayTickContext {
        DisplayTickContext {
            now,
            conn_state: self.telemetry.conn_state,
            is_cloud: self.is_cloud_mode(),
            supports_quiet: true,
            has_display_write: true,
            has_brightness_write: true,
            cloud_write_brightness: true,
            cloud_write_timer: true,
            cloud_write_clock: true,
            cloud_write_appearance: true,
            mode_busy: self.mode_busy,
        }
    }

    fn apply_display_effects(&mut self, effects: Vec<DisplayEffect>) {
        for eff in effects {
            match eff {
                DisplayEffect::WriteBrightness(lvl) => {
                    self.transport.as_backend_mut().request_brightness(lvl);
                }
                DisplayEffect::WriteDisplay(req) => {
                    self.transport.as_backend_mut().request_display(req);
                }
                DisplayEffect::SetQuiet { mode, interval_s } => {
                    self.transport.as_backend_mut().set_quiet(mode, interval_s);
                }
                DisplayEffect::ExpectQuiet(on) => {
                    self.transport.as_backend_mut().expect_quiet(on);
                }
                DisplayEffect::RequestStateRead => {
                    self.transport.as_backend_mut().request_state_read();
                }
                DisplayEffect::MarkPlannedGap => {
                    self.telemetry.suspend(self.now());
                }
                DisplayEffect::SaveSettings => {
                    self.save_settings();
                }
                DisplayEffect::StatusMessage { text, .. } => {
                    self.push_log(text);
                }
                DisplayEffect::TraceRequest { origin, kind, value } => {
                    self.push_log(format!("REQUEST {kind} = {value} · {origin}"));
                }
                DisplayEffect::TraceNote { what, policy } => {
                    self.push_log(format!("POLICY {what}: {policy}"));
                }
                DisplayEffect::QuietChanged => {}
            }
        }
    }

    // ------------------------------------------------------------------------- User Actions
    /// Connect or disconnect. `true` means that connecting needs something first, which the Devices
    /// page explains and offers; the caller opens that page.
    #[must_use]
    pub fn toggle_connect(&mut self) -> bool {
        if self.telemetry.conn_state == ConnState::Connected {
            self.telemetry.connection.expect_loss(LossCause::Requested);
        }
        if self.simulated() {
            let backend = self.transport.as_backend_mut();
            if backend.state() == ConnState::Disconnected {
                backend.connect();
            } else {
                backend.disconnect(None);
            }
            return false;
        }
        let connecting = self.transport.as_backend().state() == ConnState::Disconnected;
        if self.is_cloud_mode() {
            if connecting {
                if !self.transport.as_backend().has_session() {
                    self.account_feedback =
                        "Sign in to your UGREEN account here to connect through the Cloud.".into();
                    return true;
                }
                netpolicy::set_cloud_allowed(true);
                self.transport.as_backend_mut().connect();
            } else {
                self.transport.as_backend_mut().disconnect(Some(5.0));
            }
        } else if connecting {
            if self.settings.active_data.address.is_empty() {
                self.push_log("No charger Bluetooth address configured.");
                self.account_feedback =
                    "No charger is set up for Bluetooth. Set one up here to connect.".into();
                return true;
            }
            netpolicy::set_cloud_allowed(false);
            self.transport.as_backend_mut().connect();
        } else {
            self.transport.as_backend_mut().disconnect(None);
        }
        false
    }

    /// Ask for confirmation of a charging mode in `surface`.
    pub fn request_mode(&mut self, idx: i32, surface: Surface) {
        if !self.mode_write_allowed() || self.mode_busy {
            return;
        }
        let clamped = idx.clamp(0, 3);
        if clamped == self.active_mode {
            return;
        }
        self.confirm_mode = clamped;
        self.confirm_surface = surface;
    }

    pub fn confirm_mode_apply(&mut self) {
        let target = self.confirm_mode;
        self.confirm_mode = -1;
        if !(0..=3).contains(&target) || !self.mode_write_allowed() {
            return;
        }
        let (code, mask) = match target {
            0 => (0x00, None),
            1 => (0x01, None),
            2 => (0x03, Some(0x01)),
            _ => (0x03, Some(0x05)),
        };
        self.mode_busy = true;
        self.mode_status_text = format!("Applying {}…", MODE_LABELS[target as usize]);
        self.transport
            .as_backend_mut()
            .request_mode_change(code, mask);
    }

    pub fn cancel_mode_apply(&mut self) {
        self.confirm_mode = -1;
    }

    /// Withdraw an unanswered question when its window closes. A confirmed change keeps running.
    pub fn cancel_mode_question_of(&mut self, surface: Surface) {
        if self.confirm_surface == surface {
            self.confirm_mode = -1;
        }
    }

    /// The mode `surface` is asking about and its name, or -1.
    fn mode_question(&self, surface: Surface) -> (i32, SharedString) {
        match MODE_LABELS.get(usize::try_from(self.confirm_mode).unwrap_or(usize::MAX)) {
            Some(name) if self.confirm_surface == surface => (self.confirm_mode, (*name).into()),
            _ => (-1, SharedString::new()),
        }
    }

    /// Why no charger setting can be changed by hand right now.
    pub fn controls_blocked(&self) -> Option<&'static str> {
        let ctx = self.display_tick_ctx(self.now());
        let why = self.display.manual_blocked(&ctx, self.telemetry.last_state.as_ref());
        if self.ui_health() == UiHealth::Unavailable {
            return Some("the charger is offline in UGREEN Cloud");
        }
        if matches!(
            self.telemetry.conn_state,
            ConnState::Discovering | ConnState::Connecting | ConnState::Reconnecting
        ) {
            return Some("the app is still connecting to the charger");
        }
        if why.is_none() && self.wp_busy {
            return Some("a wallpaper is being uploaded");
        }
        why
    }

    /// Refuse a manual change that cannot be sent now. Nothing is kept for later.
    fn refused(&mut self, control: Control, what: &str) -> bool {
        let Some(why) = self.controls_blocked() else { return false };
        let now = self.now();
        self.display.note_not_sent(control, what, why, now);
        self.push_log(format!("NOT SENT {what}: {why}"));
        true
    }

    pub fn set_brightness(&mut self, level: i32) {
        let lvl = match level {
            20 | 40 | 60 | 80 | 100 => level as u8,
            _ => return,
        };
        if self.refused(Control::Brightness, &format!("brightness {lvl}%")) {
            return;
        }
        let ctx = self.display_tick_ctx(self.now());
        let last = self.telemetry.last_state.clone();
        let effects = self.display.request_brightness(lvl, &ctx, &mut self.settings, last.as_ref());
        self.apply_display_effects(effects);
        self.show_requested_display();
    }

    fn change_display(
        &mut self,
        control: Control,
        what: &str,
        clock_on: Option<bool>,
        appearance: Option<(bool, u8, String)>,
        timer: Option<u8>,
    ) {
        if self.refused(control, what) {
            return;
        }
        let ctx = self.display_tick_ctx(self.now());
        let last = self.telemetry.last_state.clone();
        let (_, effects) =
            self.display
                .request_appearance(clock_on, appearance, timer, "ui", &ctx, &mut self.settings, last.as_ref());
        self.apply_display_effects(effects);
        self.show_requested_display();
    }

    /// End a manual hold so tonight's schedule applies again.
    pub fn resume_night_schedule(&mut self) {
        let now = self.now();
        self.display.resume_night(now);
        let ctx = self.display_tick_ctx(now);
        let last = self.telemetry.last_state.clone();
        let effects = self.display.tick(&ctx, &mut self.settings, last.as_ref());
        self.apply_display_effects(effects);
        self.refresh_monitoring_status(now);
    }

    pub fn resume_brightness_schedule(&mut self) {
        let now = self.now();
        self.display.resume_brightness(now);
        self.display
            .sync_settings_from_controllers(&mut self.settings, now);
        self.save_settings();
        let ctx = self.display_tick_ctx(now);
        let last = self.telemetry.last_state.clone();
        let effects = self.display.tick(&ctx, &mut self.settings, last.as_ref());
        self.apply_display_effects(effects);
    }

    pub fn set_sleep_timer(&mut self, mins: i32) {
        if matches!(mins, 0 | 1 | 5 | 10 | 30) {
            self.change_display(Control::Timeout, "screen timeout", None, None, Some(mins as u8));
        }
    }

    pub fn set_clock_style(&mut self, style: i32) {
        let layout = (self.clock_24h, u8::from(style == 1), self.active_wallpaper_id.clone());
        self.change_display(Control::Clock, "clock position", None, Some(layout), None);
    }

    pub fn set_clock_format(&mut self, time_24h: bool) {
        let layout = (time_24h, self.clock_style as u8, self.active_wallpaper_id.clone());
        self.change_display(Control::Clock, "clock format", None, Some(layout), None);
    }

    pub fn select_wallpaper(&mut self, wid: &str) {
        let layout = (self.clock_24h, self.clock_style as u8, wid.to_string());
        self.change_display(Control::Wallpaper, "wallpaper", None, Some(layout), None);
    }

    pub fn sync_clock_now(&mut self) {
        if self.refused(Control::ClockSync, "the time of this PC") {
            return;
        }
        let now = self.now();
        match self.transport.as_backend_mut().request_clock_sync() {
            Ok(()) => {
                self.display.note_clock_requested(now);
                self.push_log("CLOCK SET 06 queued (manual)");
            }
            Err(e) => {
                self.display.note_not_sent(Control::ClockSync, "the time of this PC", &e, now);
                self.push_log(format!("CLOCK SET 06 refused: {e}"));
            }
        }
    }

    pub fn set_night_mode(&mut self, mode: &str) {
        if !matches!(mode, "off" | "clock" | "dark") {
            return;
        }
        let now = self.now();
        let (_, effects) = self.display.set_night_mode(mode, &mut self.settings, now);
        self.apply_display_effects(effects);
        let ctx = self.display_tick_ctx(now);
        let last = self.telemetry.last_state.clone();
        let tick_eff = self.display.tick(&ctx, &mut self.settings, last.as_ref());
        self.apply_display_effects(tick_eff);
    }

    pub fn set_night_policy(&mut self, policy: &str) {
        if night::ble_policy_label(policy).is_none() {
            return;
        }
        let now = self.now();
        self.settings.active_data.night_ble_policy = policy.to_string();
        self.save_settings();
        self.display.configure(&self.settings, now);
        let ctx = self.display_tick_ctx(now);
        let last = self.telemetry.last_state.clone();
        let effects = self.display.tick(&ctx, &mut self.settings, last.as_ref());
        self.apply_display_effects(effects);
    }

    pub fn set_night_sample_min(&mut self, mins: i32) {
        let m = match mins {
            5 | 10 | 15 | 30 | 60 => mins as u16,
            _ => return,
        };
        let now = self.now();
        self.settings.active_data.night_sample_min = m;
        self.save_settings();
        self.display.configure(&self.settings, now);
        let ctx = self.display_tick_ctx(now);
        let last = self.telemetry.last_state.clone();
        let effects = self.display.tick(&ctx, &mut self.settings, last.as_ref());
        self.apply_display_effects(effects);
    }

    pub fn select_transport(&mut self, idx: i32) {
        let target_kind = if idx == 0 {
            TransportKind::Cloud
        } else {
            TransportKind::Bluetooth
        };
        if target_kind == self.transport.kind() {
            return;
        }
        #[cfg(simulator)]
        if self.simulated() {
            self.switch_simulated_provider(target_kind);
            return;
        }
        if target_kind == TransportKind::Bluetooth && !self.unreleased_ble_reason.is_empty() {
            self.push_log(format!(
                "SWITCH BLOCKED: {} {RELEASE_ACTION}",
                self.unreleased_ble_reason
            ));
            return;
        }
        if !self.ble_probe.stop(7.0) {
            self.push_log(
                "The Bluetooth check is still stopping. Try again in a few seconds.",
            );
            return;
        }
        self.ble_probe_busy = false;

        // From here on the old transport stops. The change counts as made with the first new reading.
        self.telemetry.connection.request(target_kind, self.now());
        let prev_kind = self.transport.kind();
        if target_kind != TransportKind::Cloud {
            netpolicy::set_cloud_allowed(false);
        }

        // Strict single-engine teardown with verified BLE link release before constructing target.
        self.transport.as_backend_mut().disconnect(None);
        let ok = self
            .transport
            .as_backend_mut()
            .shutdown(STOP_TIMEOUT_S, prev_kind == TransportKind::Bluetooth);
        let report = self.transport.as_backend().stop_report();
        if prev_kind == TransportKind::Bluetooth {
            if !ok {
                self.unreleased_ble_reason =
                    "The Bluetooth connection did not stop in time.".into();
                self.push_log(format!("{} {RELEASE_ACTION}", self.unreleased_ble_reason));
            } else if report.link_closed == Some(false) {
                self.unreleased_ble_reason =
                    "The Bluetooth disconnect did not complete, so Windows may still hold the charger."
                        .into();
                self.push_log(format!("{} {RELEASE_ACTION}", self.unreleased_ble_reason));
            } else if report.link_released == Some(true) {
                self.push_log("Bluetooth link released and confirmed via passive advertisement.");
            }
        }

        // Drop previous engine completely BEFORE constructing the next one.
        self.cloud_rx = None;
        self.ble_rx = None;
        self.ble_rssi = None;
        self.display.reset_quiet_on_transport_switch();

        let (next_transport, cloud_rx, ble_rx) = Self::build_transport_engine(
            target_kind,
            self.rt.handle().clone(),
            &self.paths,
            &self.settings,
            self.http_transport.clone(),
            self.ble_radio.clone(),
            self.accounts.clone(),
            self.recent_clock_writes.clone(),
        );
        self.transport = next_transport;
        self.cloud_rx = cloud_rx;
        self.ble_rx = ble_rx;
        self.settings.transport = target_kind.as_str().to_string();
        self.telemetry.set_acquisition(self.settings.acquisition(), self.now());
        netpolicy::set_cloud_allowed(target_kind == TransportKind::Cloud);
        let mono = self.started_at.elapsed().as_secs_f64();
        self.on_conn_state(ConnState::Disconnected, "transport switched", mono, self.now());
        self.push_log(format!("Switched transport to {}", target_kind.display_name()));
        self.save_settings();

        if self.settings.auto_connect {
            self.try_autoconnect();
        }
    }

    pub fn toggle_pref(&mut self, key: &str) {
        match key {
            "clock_enabled" => {
                self.change_display(Control::Clock, "clock on or off", Some(!self.clock_enabled), None, None);
            }
            "clock_24h" => {
                self.set_clock_format(!self.clock_24h);
            }
            "schedule" => {
                let now = self.now();
                self.settings.active_data.brightness_schedule_enabled =
                    !self.settings.active_data.brightness_schedule_enabled;
                self.save_settings();
                self.display.configure(&self.settings, now);
                let ctx = self.display_tick_ctx(now);
                let last = self.telemetry.last_state.clone();
                let effects = self.display.tick(&ctx, &mut self.settings, last.as_ref());
                self.apply_display_effects(effects);
            }
            "auto_connect" => {
                self.settings.auto_connect = !self.settings.auto_connect;
                self.settings.auto_reconnect = self.settings.auto_connect;
                self.transport
                    .as_backend_mut()
                    .set_auto_reconnect(self.settings.auto_reconnect);
                self.save_settings();
            }
            "close_to_tray" => {
                self.settings.close_to_tray = !self.settings.close_to_tray;
                self.save_settings();
            }
            "autostart" => {
                if !self.autostart_editable() {
                    return;
                }
                self.settings.autostart_enabled = !self.settings.autostart_enabled;
                let res = sync_autostart(self.settings.autostart_enabled, true);
                self.push_log(format!("AUTOSTART: {}", res.message));
                self.save_settings();
            }
            "csv" => {
                self.settings.csv_enabled = !self.settings.csv_enabled;
                self.apply_csv_preference();
                self.save_settings();
            }
            "mode_cloud" => {
                self.settings.cloud_mode_control_enabled = !self.settings.cloud_mode_control_enabled;
                if let Some(cloud) = self.transport.as_cloud_mut() {
                    cloud.set_cloud_mode_control_enabled(self.settings.cloud_mode_control_enabled);
                }
                self.save_settings();
            }
            "mode_ble" => {
                self.settings.mode_control_enabled = !self.settings.mode_control_enabled;
                if let ActiveTransport::Bluetooth(ref mut ble) = self.transport {
                    ble.set_mode_control_enabled(self.settings.mode_control_enabled);
                }
                self.save_settings();
            }
            "frame_log_pause" => {
                self.activity.toggle_pause();
            }
            _ => {}
        }
    }

    pub fn run_ble_probe(&mut self) {
        if self.simulated() {
            self.ble_probe_result =
                "Not available while telemetry is simulated.".into();
            return;
        }
        if !self.is_cloud_mode() {
            self.ble_probe_result =
                "Passive Bluetooth check is only used in UGREEN Cloud mode (direct BLE is already active).".into();
            return;
        }
        let target = self.settings.active_data.address.clone();
        if target.trim().is_empty() {
            self.ble_probe_result = "No charger Bluetooth address configured.".into();
            return;
        }
        let tx = self.probe_tx.clone();
        if self
            .ble_probe
            .start_check(target, BLE_PROBE_WINDOW_S, move |res| {
                let _ = tx.send(res);
            })
        {
            self.ble_probe_busy = true;
            self.ble_probe_result =
                "Listening passively for 12 s (zero BLE connections opened)…".into();
        }
    }

    pub(crate) fn map_account_devices(&self, chargers: &[AccountChargerEntry]) -> Vec<AccountDeviceData> {
        let active_addr = norm_address(&self.settings.active_data.address);
        chargers
            .iter()
            .map(|c| {
                let is_online = c.online == Some(true);
                let is_configured =
                    !active_addr.is_empty() && norm_address(&c.address) == active_addr;
                AccountDeviceData {
                    name: c.name.clone().into(),
                    serial: c.device_code.clone().into(),
                    address: c.address.clone().into(),
                    online_text: match c.online {
                        Some(true) => "Online".into(),
                        Some(false) => "Offline".into(),
                        None => "Status unknown".into(),
                    },
                    is_online,
                    is_configured,
                }
            })
            .collect()
    }

    pub fn is_cloud_gateway_healthy(&self) -> bool {
        self.transport
            .as_cloud()
            .is_some_and(|c| c.is_gateway_healthy_for(&self.settings.active_data.address))
    }

    /// Find an existing profile for `address` (preserving user schedules & night settings) or add a new one.
    pub fn ensure_profile_and_select(&mut self, address: &str, name: &str) {
        let norm = norm_address(address);
        if norm.is_empty() {
            return;
        }
        if let Some(existing_id) = self
            .settings
            .profiles
            .iter()
            .find(|p| norm_address(&p.data.address) == norm)
            .map(|p| p.id.clone())
        {
            let _ = self.settings.select(&existing_id);
        } else {
            let prof = self.settings.new_profile(&norm, name, None);
            self.settings.add_profile(prof, true);
        }
        self.settings.charger_selection_removed = false;
        self.save_settings();
        if let Some(cloud) = self.transport.as_cloud() {
            cloud.set_target_address(&norm);
        }
    }

    fn handle_async_result(&mut self, res: AsyncUiResult) {
        match res {
            AsyncUiResult::SignInSuccess {
                region,
                chargers,
                gateway,
                gateway_error,
                pending_action,
            } => {
                self.signin_sheet_busy = false;
                self.signin_sheet_open = false;
                self.signin_sheet_error.clear();
                self.account_busy = false;
                self.settings.cloud_region = region;
                self.save_settings();

                let mut gateway_note = String::new();
                match gateway {
                    GatewayLinkOutcome::Established {
                        stored,
                        gateway: gw,
                        charger,
                    } => {
                        self.ensure_profile_and_select(&charger.address, &charger.name);
                        if !self.is_cloud_mode() {
                            self.select_transport(0);
                        }
                        if let Some(cloud) = self.transport.as_cloud_mut() {
                            if let Err(e) = cloud.install_session(*stored, gw) {
                                gateway_note = format!(" Cloud link note: {e}.");
                            } else {
                                netpolicy::set_cloud_allowed(true);
                                cloud.connect();
                                gateway_note =
                                    " Cloud Monitoring Link connected automatically (no second sign-in needed).".into();
                            }
                        } else {
                            let _ =
                                CloudSessionStore::save(&self.paths.settings_dir, &stored.to_json_map());
                        }
                    }
                    GatewayLinkOutcome::PreservedHealthy => {
                        if let Some(cloud) = self.transport.as_cloud() {
                            cloud.merge_account_chargers(chargers.clone());
                        }
                        gateway_note = " Active Cloud monitoring remained undisturbed.".into();
                    }
                    GatewayLinkOutcome::NoMatchingCharger | GatewayLinkOutcome::Skipped => {
                        if let Some(err) = gateway_error {
                            gateway_note = format!(" Gateway link deferred: {err}.");
                        }
                    }
                }

                self.account_devices = self.map_account_devices(&chargers);
                self.inventory_inflight = false;
                self.inventory_from_cache = false;
                self.inventory_error.clear();
                self.inventory_last_error_at = None;
                self.inventory_loaded_at = Some(Instant::now());
                self.inventory_state = if self.account_devices.is_empty() {
                    InventoryState::Empty
                } else {
                    InventoryState::Loaded
                };
                self.account_feedback = format!(
                    "Signed in ({} X783 found; password discarded).{gateway_note}",
                    chargers.len()
                );

                // Continue the action that triggered sign-in (single-click UX!)
                match pending_action {
                    PendingAuthAction::None | PendingAuthAction::RefreshDevices => {}
                    PendingAuthAction::ReconnectCloud => {
                        if !self.is_cloud_gateway_healthy() && !self.settings.active_data.address.is_empty() {
                            self.reconnect_cloud();
                        }
                    }
                    PendingAuthAction::UseCharger { address, name } => {
                        self.select_account_charger(address, name);
                    }
                    PendingAuthAction::UnbindDevice { serial, name } => {
                        self.confirm_unbind_serial = serial;
                        self.confirm_unbind_name = name;
                        self.confirm_unbind_device();
                    }
                    PendingAuthAction::UploadWallpaper => {
                        self.start_wallpaper_upload();
                    }
                    PendingAuthAction::VerifyJournal => {
                        self.verify_pending_journal();
                    }
                }
            }
            AsyncUiResult::SignInFailed { error } => {
                self.signin_sheet_busy = false;
                self.account_busy = false;
                self.signin_sheet_error = error;
            }
            AsyncUiResult::DevicesRefreshed { chargers, feedback } => {
                self.account_busy = false;
                self.inventory_inflight = false;
                self.inventory_from_cache = false;
                self.inventory_error.clear();
                self.inventory_last_error_at = None;
                self.inventory_loaded_at = Some(Instant::now());
                if let Some(cloud) = self.transport.as_cloud() {
                    cloud.merge_account_chargers(chargers.clone());
                }
                self.account_devices = self.map_account_devices(&chargers);
                self.inventory_state = if self.account_devices.is_empty() {
                    InventoryState::Empty
                } else {
                    InventoryState::Loaded
                };
                self.account_feedback = feedback;
            }
            AsyncUiResult::DevicesRefreshFailed {
                error,
                unauthenticated,
                interactive,
            } => {
                self.account_busy = false;
                self.inventory_inflight = false;
                self.inventory_last_error_at = Some(Instant::now());
                if unauthenticated {
                    self.inventory_error.clear();
                    self.inventory_state = InventoryState::Unauthenticated;
                    if interactive {
                        self.open_sign_in_sheet_for(
                            PendingAuthAction::RefreshDevices,
                            Some(error),
                        );
                    } else {
                        self.account_feedback = error;
                    }
                } else {
                    self.inventory_error = error.clone();
                    self.inventory_state = InventoryState::Error;
                    if interactive {
                        self.account_feedback = error;
                    }
                }
            }
            AsyncUiResult::AuthRequiredFor { action, reason } => {
                self.account_busy = false;
                self.inventory_inflight = false;
                self.recovery_busy = false;
                self.wp_busy = false;
                if self.wp_upload_state == WallpaperUploadState::Uploading {
                    self.wp_upload_state = if self.wp_prepared.is_some() {
                        WallpaperUploadState::Ready
                    } else {
                        WallpaperUploadState::Empty
                    };
                }
                if let Some(cloud) = self.transport.as_cloud() {
                    cloud.set_paused_for_upload(false);
                }
                self.open_sign_in_sheet_for(action, Some(reason));
            }
            AsyncUiResult::GatewayLinked {
                stored,
                gateway,
                chargers,
                target_addr,
                target_name,
                feedback,
            } => {
                self.account_busy = false;
                self.ensure_profile_and_select(&target_addr, &target_name);
                if !self.is_cloud_mode() {
                    self.select_transport(0);
                }
                if let Some(cloud) = self.transport.as_cloud_mut() {
                    if let Err(e) = cloud.install_session(*stored, gateway) {
                        self.account_feedback = format!("Could not activate Cloud link: {e}");
                    } else {
                        netpolicy::set_cloud_allowed(true);
                        cloud.connect();
                        self.account_feedback = feedback;
                    }
                }
                self.account_devices = self.map_account_devices(&chargers);
                self.inventory_from_cache = false;
                self.inventory_loaded_at = Some(Instant::now());
                self.inventory_state = if self.account_devices.is_empty() {
                    InventoryState::Empty
                } else {
                    InventoryState::Loaded
                };
            }
            AsyncUiResult::UnbindFinished {
                feedback,
                refreshed_chargers,
            } => {
                self.account_busy = false;
                self.account_feedback = feedback;
                if let Some(list) = refreshed_chargers {
                    if let Some(cloud) = self.transport.as_cloud() {
                        cloud.merge_account_chargers(list.clone());
                    }
                    self.account_devices = self.map_account_devices(&list);
                    self.inventory_from_cache = false;
                    self.inventory_loaded_at = Some(Instant::now());
                    self.inventory_state = if self.account_devices.is_empty() {
                        InventoryState::Empty
                    } else {
                        InventoryState::Loaded
                    };
                }
            }
            AsyncUiResult::WallpaperReplaceQuestion => {
                self.wp_busy = false;
                self.wp_upload_state = WallpaperUploadState::Ready;
                self.wp_stage_text.clear();
                if let Some(cloud) = self.transport.as_cloud() {
                    cloud.set_paused_for_upload(false);
                }
                self.wp_replace = Some(ReplaceQuestion { ids: Vec::new(), active: None });
            }
            AsyncUiResult::WallpaperUploadFinished {
                ok,
                stage,
                wid,
                md5_hex,
                stored_jpeg,
                duplicate_existing,
                stage_text,
                error,
            } => {
                self.wp_busy = false;
                if let Some(cloud) = self.transport.as_cloud_mut() {
                    cloud.set_paused_for_upload(false);
                    if ok && !duplicate_existing {
                        cloud.request_state_read();
                    }
                }
                self.wp_stage_text = stage_text;
                self.wp_error_text = error;
                if !wid.is_empty() {
                    let wid_up = wid.to_ascii_uppercase();
                    let stored = duplicate_existing || stage == Some(UploadStage::Installed);
                    self.wp_last_uploaded_id = wid_up.clone();
                    if !md5_hex.is_empty() {
                        self.wp_last_uploaded_md5 = md5_hex.clone();
                    }
                    self.wp_duplicate_detected = duplicate_existing;
                    // `sync_wallpaper_upload` goes on from here with what the charger reports
                    self.wp_upload_state =
                        if stored { WallpaperUploadState::Stored } else { WallpaperUploadState::Uploaded };
                    if stored && !self
                        .stored_wallpapers
                        .iter()
                        .any(|w| w.eq_ignore_ascii_case(&wid_up))
                    {
                        self.stored_wallpapers.push(wid_up.clone());
                    }
                    // Cache uploaded wallpaper locally (in dev/profile-isolated local_dir) so
                    // Stored Wallpapers and Display Studio immediately display its real thumbnail.
                    if !stored_jpeg.is_empty() {
                        let cache_dir = self.paths.local_dir.join("wallpapers").join("030002");
                        let _ = download_and_cache_preview_sync_write(
                            &cache_dir,
                            &wid_up,
                            &stored_jpeg,
                            0,
                        );
                        self.wallpaper_thumbs.remove(&wid_up);
                        self.wallpaper_screen_rgb.remove(&wid_up);
                        self.last_tft_cache = None;
                    }
                    // Record custom wallpaper metadata in settings for duplicate prevention across restarts.
                    if !md5_hex.is_empty() {
                        self.settings
                            .active_data
                            .custom_wallpapers
                            .retain(|e| !e.id.eq_ignore_ascii_case(&wid_up));
                        self.settings.active_data.custom_wallpapers.push(
                            x783_core::config::CustomWallpaperEntry {
                                id: wid_up,
                                uploaded: now_epoch_s(),
                                size: stored_jpeg.len() as u64,
                                md5: md5_hex,
                                state: match stage {
                                    _ if stored => "installed",
                                    Some(UploadStage::Acknowledged) => "reported",
                                    _ => "registered",
                                }
                                .into(),
                            },
                        );
                        self.save_settings();
                    }
                } else {
                    self.wp_upload_state = if self.wp_prepared.is_some() {
                        WallpaperUploadState::Ready
                    } else {
                        WallpaperUploadState::Empty
                    };
                }
            }
            AsyncUiResult::SetupMaterialFinished { feedback } => {
                self.account_busy = false;
                self.account_feedback = feedback;
                self.material_note = self.account_feedback.clone();
            }
            AsyncUiResult::JournalVerifyFinished {
                feedback,
                still_pending,
            } => {
                self.recovery_busy = false;
                self.pending_journal_banner = still_pending;
                self.account_feedback = feedback;
            }
            AsyncUiResult::FeedbackOnly { feedback } => {
                self.account_busy = false;
                self.recovery_busy = false;
                self.account_feedback = feedback;
            }
        }
    }

    pub fn open_sign_in_sheet_for(&mut self, action: PendingAuthAction, notice: Option<String>) {
        let snap = self.auth_broker.snapshot();
        let region = if !snap.region.is_empty() {
            snap.region
        } else {
            self.settings.cloud_region.clone()
        };
        self.signin_prefill_region = Some(region);
        if !snap.email.is_empty() {
            self.signin_prefill_email = Some(snap.email);
        }
        self.signin_sheet_context = action.context_label();
        self.signin_sheet_error = notice.unwrap_or_default();
        self.pending_auth_action = action;
        self.signin_sheet_busy = false;
        self.signin_sheet_open = true;
    }

    pub fn close_sign_in_sheet(&mut self) {
        if self.signin_sheet_busy {
            return;
        }
        self.signin_sheet_open = false;
        self.signin_sheet_error.clear();
        self.pending_auth_action = PendingAuthAction::None;
    }

    pub fn account_sign_in(&mut self, region: String, email: String, password: String) {
        let password = Zeroizing::new(password);
        if self.simulated() {
            self.signin_sheet_error = "Not available while telemetry is simulated.".into();
            return;
        }
        if email.trim().is_empty() || password.is_empty() {
            self.signin_sheet_error = "Enter both your UGREEN email and password.".into();
            return;
        }
        self.signin_sheet_busy = true;
        self.signin_sheet_error.clear();
        self.account_busy = true;

        let broker = self.auth_broker.clone();
        let tx = self.async_tx.clone();
        let pending_action = std::mem::replace(&mut self.pending_auth_action, PendingAuthAction::None);
        let existing_gw_healthy = self.is_cloud_gateway_healthy();
        let link_gateway_if_needed = self.is_cloud_mode()
            || matches!(
                pending_action,
                PendingAuthAction::ReconnectCloud | PendingAuthAction::UseCharger { .. }
            );
        let target_addr = match &pending_action {
            PendingAuthAction::UseCharger { address, .. } => Some(address.clone()),
            _ => {
                let cur = self.settings.active_data.address.clone();
                (!cur.is_empty()).then_some(cur)
            }
        };
        let gw_transport = self
            .transport
            .as_cloud()
            .map(|c| c.gateway_transport())
            .unwrap_or_else(|| self.http_transport.clone());

        netpolicy::set_cloud_allowed(true);

        self.rt.spawn(async move {
            let res = broker
                .sign_in_and_link(
                    &region,
                    email.trim(),
                    password,
                    target_addr.as_deref(),
                    existing_gw_healthy,
                    link_gateway_if_needed,
                    gw_transport,
                    2.0,
                )
                .await;
            match res {
                Ok(out) => {
                    let _ = tx.send(AsyncUiResult::SignInSuccess {
                        region: out.region,
                        chargers: out.chargers,
                        gateway: out.gateway,
                        gateway_error: out.gateway_error,
                        pending_action,
                    });
                }
                Err(e) => {
                    let _ = tx.send(AsyncUiResult::SignInFailed {
                        error: format!("Sign-in failed: {e}"),
                    });
                }
            }
        });
    }

    pub fn request_forget_account(&mut self) {
        self.confirm_forget_account = true;
    }

    pub fn cancel_forget_account(&mut self) {
        self.confirm_forget_account = false;
    }

    pub fn account_sign_out(&mut self, forget: bool) {
        self.confirm_forget_account = false;
        self.auth_broker.sign_out(forget);
        self.inventory_inflight = false;
        self.inventory_loaded_at = None;
        self.inventory_last_error_at = None;
        self.inventory_error.clear();
        self.inventory_state = InventoryState::Unauthenticated;
        if forget {
            if let Some(cloud) = self.transport.as_cloud_mut() {
                cloud.sign_out_gateway();
            } else {
                CloudSessionStore::delete(&self.paths.settings_dir);
            }
            self.account_devices.clear();
            self.inventory_from_cache = false;
            self.account_feedback =
                "UGREEN Account and Cloud Monitoring Link credentials forgotten from this PC.".into();
        } else {
            self.account_feedback =
                "Signed out of UGREEN Account (email kept; active Cloud monitoring unaffected).".into();
        }
    }

    /// Hydrate cached chargers from `cloud-session.bin` (zero network) so the Devices view is
    /// immediately informative while waiting for a fresh live inventory read.
    pub fn hydrate_cached_inventory(&mut self) {
        if !self.account_devices.is_empty() {
            return;
        }
        if let Some(sess) = self.transport.as_cloud().and_then(|c| c.stored_session())
            && !sess.chargers.is_empty()
        {
            self.account_devices = self.map_account_devices(&sess.chargers);
            self.inventory_from_cache = true;
            self.inventory_state = InventoryState::Loaded;
        } else if !self.auth_broker.snapshot().signed_in {
            self.inventory_state = InventoryState::Unauthenticated;
        }
    }

    /// Pure decision rule for lazy automatic Devices inventory fetch:
    /// - Never runs in offline Demo mode or offline Local Bluetooth mode.
    /// - Never opens a Sign-In prompt when unauthenticated.
    /// - Strictly deduplicates in-flight requests.
    /// - Refreshes only when never loaded or cache is stale (`>= 120 s`), respecting a `30 s` error cooldown.
    pub fn should_auto_fetch_inventory(&self, now: Instant) -> bool {
        if self.simulated() || !self.is_cloud_mode() || self.inventory_inflight {
            return false;
        }
        if !self.auth_broker.snapshot().signed_in {
            return false;
        }
        let stale = self.inventory_loaded_at.is_none_or(|t| {
            now.saturating_duration_since(t) >= Duration::from_secs(INVENTORY_STALE_AFTER_S)
        });
        let cooled_down = self.inventory_last_error_at.is_none_or(|t| {
            now.saturating_duration_since(t) >= Duration::from_secs(INVENTORY_ERROR_COOLDOWN_S)
        });
        stale && cooled_down
    }

    /// Invoked whenever the user opens or switches to the Devices tab (Tab 3).
    pub fn on_devices_tab_opened(&mut self) {
        if self.simulated() {
            return;
        }
        self.hydrate_cached_inventory();
        if !self.auth_broker.snapshot().signed_in {
            if self.account_devices.is_empty() {
                self.inventory_state = InventoryState::Unauthenticated;
            }
            return;
        }
        if self.should_auto_fetch_inventory(Instant::now()) {
            self.fetch_account_inventory(false);
        }
    }

    pub fn account_refresh_devices(&mut self) {
        if self.simulated() {
            self.account_feedback = "Demo mode: no live UGREEN account contacted.".into();
            return;
        }
        // Single-click UX: if signed out, open the unified Sign-In Sheet immediately and auto-refresh upon login!
        if !self.auth_broker.snapshot().signed_in {
            self.open_sign_in_sheet_for(PendingAuthAction::RefreshDevices, None);
            return;
        }
        self.fetch_account_inventory(true);
    }

    fn fetch_account_inventory(&mut self, interactive: bool) {
        if self.inventory_inflight {
            return;
        }
        self.inventory_inflight = true;
        self.inventory_error.clear();
        if self.account_devices.is_empty() {
            self.inventory_state = InventoryState::Loading;
        }
        if interactive {
            self.account_busy = true;
            self.account_feedback = "Refreshing chargers in your UGREEN account…".into();
        }
        let broker = self.auth_broker.clone();
        let region = self.settings.cloud_region.clone();
        let tx = self.async_tx.clone();
        netpolicy::set_cloud_allowed(true);

        self.rt.spawn(async move {
            match broker
                .ensure_account(Some(&region), AuthPurpose::AccountOperation, None)
                .await
            {
                Ok(managed) => {
                    let list_res = AccountFlowCoordinator::read_inventory_with_retry(&managed).await;
                    managed.sign_out();
                    match list_res {
                        Ok(list) => {
                            let chargers = account_chargers(&list);
                            let count = chargers.len();
                            let _ = tx.send(AsyncUiResult::DevicesRefreshed {
                                chargers,
                                feedback: if interactive {
                                    format!(
                                        "Account inventory refreshed ({count} X783 charger{} found).",
                                        if count == 1 { "" } else { "s" }
                                    )
                                } else {
                                    String::new()
                                },
                            });
                        }
                        Err(err) if err.is_session_expired() => {
                            let _ = tx.send(AsyncUiResult::DevicesRefreshFailed {
                                error: "Your UGREEN account sign-in was ended (e.g. by the phone app). Sign in again to refresh devices — Cloud monitoring is unaffected.".into(),
                                unauthenticated: true,
                                interactive,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(AsyncUiResult::DevicesRefreshFailed {
                                error: format!("Could not refresh account inventory: {e}"),
                                unauthenticated: false,
                                interactive,
                            });
                        }
                    }
                }
                Err(err) if err.is_session_expired() => {
                    let _ = tx.send(AsyncUiResult::DevicesRefreshFailed {
                        error: "Your UGREEN account sign-in was ended (e.g. by the phone app). Sign in again to refresh devices — Cloud monitoring is unaffected.".into(),
                        unauthenticated: true,
                        interactive,
                    });
                }
                Err(e) => {
                    let _ = tx.send(AsyncUiResult::DevicesRefreshFailed {
                        error: format!("Account check failed: {e}"),
                        unauthenticated: false,
                        interactive,
                    });
                }
            }
        });
    }

    pub fn reconnect_cloud(&mut self) {
        if self.simulated() {
            self.account_feedback = "Demo mode: Cloud reconnection simulated.".into();
            return;
        }
        let target_addr = self.settings.active_data.address.clone();
        if target_addr.is_empty() {
            if !self.auth_broker.snapshot().signed_in {
                self.open_sign_in_sheet_for(PendingAuthAction::ReconnectCloud, None);
            } else {
                self.account_refresh_devices();
            }
            return;
        }
        let target_name = self
            .settings
            .active()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "UGREEN X783".into());
        if !self.auth_broker.snapshot().signed_in {
            self.open_sign_in_sheet_for(PendingAuthAction::ReconnectCloud, None);
            return;
        }
        self.establish_cloud_link_for(target_addr, target_name, PendingAuthAction::ReconnectCloud);
    }

    pub fn select_account_charger(&mut self, address: String, name: String) {
        if self.simulated() || address.trim().is_empty() {
            return;
        }
        let action = PendingAuthAction::UseCharger {
            address: address.clone(),
            name: name.clone(),
        };
        if !self.auth_broker.snapshot().signed_in {
            self.open_sign_in_sheet_for(action, None);
            return;
        }
        self.establish_cloud_link_for(address, name, action);
    }

    fn establish_cloud_link_for(
        &mut self,
        target_addr: String,
        target_name: String,
        fallback_action: PendingAuthAction,
    ) {
        self.account_busy = true;
        self.account_feedback = format!("Linking Cloud monitoring for {target_name}…");
        let broker = self.auth_broker.clone();
        let region = self.settings.cloud_region.clone();
        let gw_transport = self
            .transport
            .as_cloud()
            .map(|c| c.gateway_transport())
            .unwrap_or_else(|| self.http_transport.clone());
        let tx = self.async_tx.clone();
        netpolicy::set_cloud_allowed(true);

        self.rt.spawn(async move {
            match broker
                .establish_gateway_for_charger(Some(&region), &target_addr, gw_transport, 2.0)
                .await
            {
                Ok((stored, gateway, chargers)) => {
                    let _ = tx.send(AsyncUiResult::GatewayLinked {
                        stored: Box::new(stored),
                        gateway,
                        chargers,
                        target_addr,
                        target_name: target_name.clone(),
                        feedback: format!("Cloud Monitoring Link connected for {target_name}."),
                    });
                }
                Err(err) if err.is_session_expired() => {
                    let _ = tx.send(AsyncUiResult::AuthRequiredFor {
                        action: fallback_action,
                        reason: "Sign in to re-establish your Cloud Monitoring Link.".into(),
                    });
                }
                Err(e) => {
                    let _ = tx.send(AsyncUiResult::FeedbackOnly {
                        feedback: format!("Could not link Cloud monitoring: {e}"),
                    });
                }
            }
        });
    }

    pub fn request_unbind_device(&mut self, serial: String, name: String) {
        self.confirm_unbind_serial = serial;
        self.confirm_unbind_name = name;
    }

    pub fn cancel_unbind_device(&mut self) {
        self.confirm_unbind_serial.clear();
        self.confirm_unbind_name.clear();
    }

    pub fn confirm_unbind_device(&mut self) {
        let serial = std::mem::take(&mut self.confirm_unbind_serial);
        let name = std::mem::take(&mut self.confirm_unbind_name);
        if self.simulated() || serial.trim().is_empty() {
            return;
        }
        let action = PendingAuthAction::UnbindDevice {
            serial: serial.clone(),
            name: name.clone(),
        };
        if !self.auth_broker.snapshot().signed_in {
            self.open_sign_in_sheet_for(action, None);
            return;
        }
        self.account_busy = true;
        self.account_feedback = format!("Removing \"{name}\" from your UGREEN account…");
        let broker = self.auth_broker.clone();
        let region = self.settings.cloud_region.clone();
        let tx = self.async_tx.clone();
        netpolicy::set_cloud_allowed(true);

        self.rt.spawn(async move {
            match broker
                .ensure_account(Some(&region), AuthPurpose::AccountOperation, None)
                .await
            {
                Ok(managed) => {
                    let res = managed.inner().unbind(&serial).await;
                    let refreshed = if res.is_ok() {
                        AccountFlowCoordinator::read_devices_with_retry(&managed)
                            .await
                            .ok()
                            .map(|l| account_chargers(&l))
                    } else {
                        None
                    };
                    managed.sign_out();
                    let msg = match res {
                        Ok(o) => format!("Removed \"{name}\" from UGREEN account ({o:?})."),
                        Err(e) => format!("Unbind failed: {e}"),
                    };
                    let _ = tx.send(AsyncUiResult::UnbindFinished {
                        feedback: msg,
                        refreshed_chargers: refreshed,
                    });
                }
                Err(err) if err.is_session_expired() => {
                    let _ = tx.send(AsyncUiResult::AuthRequiredFor {
                        action,
                        reason: "Sign in to confirm removing this charger from your UGREEN account.".into(),
                    });
                }
                Err(e) => {
                    let _ = tx.send(AsyncUiResult::FeedbackOnly {
                        feedback: format!("Unbind failed: {e}"),
                    });
                }
            }
        });
    }

    pub fn request_remove_local_charger(&mut self) {
        self.confirm_remove_local = true;
    }

    pub fn cancel_remove_local_charger(&mut self) {
        self.confirm_remove_local = false;
    }

    pub fn confirm_remove_local_charger(&mut self) {
        self.confirm_remove_local = false;
        self.transport.as_backend_mut().disconnect(Some(5.0));
        self.settings.active_profile.clear();
        self.settings.active_data.address.clear();
        self.settings.charger_selection_removed = true;
        self.telemetry.clear_for_charger_switch(self.settings.acquisition());
        self.clear_inspector();
        self.ble_rssi = None;
        self.mode_status_text = "Not read yet".into();
        self.save_settings();
        self.account_feedback =
            "Removed charger from this Dashboard (your UGREEN account was not changed).".into();
    }

    /// Read-only verification of an unfinished/interrupted provisioning journal entry.
    pub fn verify_pending_journal(&mut self) {
        if self.simulated() {
            self.pending_journal_banner = false;
            return;
        }
        if !self.auth_broker.snapshot().signed_in {
            self.open_sign_in_sheet_for(PendingAuthAction::VerifyJournal, None);
            return;
        }
        self.recovery_busy = true;
        self.account_feedback = "Checking charger setup status via UGREEN Cloud (read-only)…".into();
        let broker = self.auth_broker.clone();
        let region = self.settings.cloud_region.clone();
        let prov_root = self.paths.provisioning_dir.clone();
        let settings_dir = self.paths.settings_dir.clone();
        let tx = self.async_tx.clone();
        netpolicy::set_cloud_allowed(true);

        let handle = self.rt.handle().clone();
        std::thread::spawn(move || {
            handle.block_on(async move {
            let prov = ProvisioningDir::new(prov_root);
            let managed = match broker
                .ensure_account(Some(&region), AuthPurpose::AccountOperation, None)
                .await
            {
                Ok(m) => m,
                Err(err) if err.is_session_expired() => {
                    let _ = tx.send(AsyncUiResult::AuthRequiredFor {
                        action: PendingAuthAction::VerifyJournal,
                        reason: "Sign in to verify your previous charger setup status.".into(),
                    });
                    return;
                }
                Err(e) => {
                    let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                        feedback: format!("Could not check setup status: {e}"),
                        still_pending: true,
                    });
                    return;
                }
            };
            let ctx = match build_onboarding_context(&managed) {
                Ok(c) => c,
                Err(e) => {
                    managed.sign_out();
                    let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                        feedback: e,
                        still_pending: true,
                    });
                    return;
                }
            };
            managed.sign_out();

            let Ok(journal) = prov.open_journal() else {
                let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                    feedback: "Could not open local setup journal.".into(),
                    still_pending: true,
                });
                return;
            };
            let Ok(read_http) =
                ReqwestAccountHttp::new(&ctx.region, false, None, Duration::from_secs(15), true)
            else {
                let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                    feedback: "Could not initialize Cloud verification client.".into(),
                    still_pending: true,
                });
                return;
            };

            // Determine pending (serial, mac) from pending-completion.dpapi or unconfirmed_in_account
            let target = if let Some(p) = prov.load_pending_completion(None) {
                Some((p.serial, p.mac))
            } else if let Ok(list) = unconfirmed_in_account(&ctx, &journal, &read_http, None).await {
                list.into_iter().next().map(|d| (d.serial, d.mac))
            } else {
                None
            };

            let Some((serial, mac)) = target else {
                let still = prov.unconfirmed_setup(None);
                let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                    feedback: if still {
                        "Previous setup charger was not found in your UGREEN account. If it did not finish, reset the charger physically and start Setup again.".into()
                    } else {
                        "No pending setup entries remain.".into()
                    },
                    still_pending: still,
                });
                return;
            };

            let Some(gw_map) = CloudSessionStore::load(&settings_dir) else {
                let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                    feedback: "Reconnect Cloud Monitoring Link first so telemetry can be confirmed read-only.".into(),
                    still_pending: true,
                });
                return;
            };
            let now = now_epoch_s();
            let Ok(gw_creds) = GatewayCredentials::from_state(&gw_map, &ctx.region, now) else {
                let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                    feedback: "Cloud gateway credentials need reconnection before read-only verification.".into(),
                    still_pending: true,
                });
                return;
            };
            let Ok(gw_tx) =
                ReqwestGatewayTransport::new(&gw_creds.origin, Duration::from_secs(12), true)
            else {
                let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                    feedback: "Could not create gateway verifier.".into(),
                    still_pending: true,
                });
                return;
            };
            let Ok(telemetry) = CloudTelemetry::new(
                gw_creds,
                &serial,
                &mac,
                Arc::new(gw_tx),
                Duration::from_secs(2),
                5,
                None,
            ) else {
                let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                    feedback: "Could not prepare Cloud telemetry verification.".into(),
                    still_pending: true,
                });
                return;
            };

            let Ok(read_http2) =
                ReqwestAccountHttp::new(&ctx.region, false, None, Duration::from_secs(15), true)
            else {
                let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                    feedback: "Could not initialize Cloud verification client.".into(),
                    still_pending: true,
                });
                return;
            };

            match verify_completion(&serial, &mac, &ctx, &journal, &telemetry, &read_http2, None).await
            {
                Ok(dev) => {
                    prov.clear_pending_completion();
                    let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                        feedback: format!(
                            "Setup confirmed via UGREEN Cloud ({} online with fresh telemetry).",
                            dev.device_name
                        ),
                        still_pending: false,
                    });
                }
                Err(e) => {
                    let _ = tx.send(AsyncUiResult::JournalVerifyFinished {
                        feedback: format!(
                            "Setup not yet confirmed via Cloud: {}",
                            e.friendly_message()
                        ),
                        still_pending: prov.unconfirmed_setup(None),
                    });
                }
            }
            });
        });
    }

    pub fn provisioning_dir(&self) -> ProvisioningDir {
        ProvisioningDir::new(&self.paths.provisioning_dir)
    }

    pub fn setup_material_summary(&self) -> String {
        let st = self.provisioning_dir().factor_status();
        if st.ready {
            let ver = st
                .provenance
                .get("version_name")
                .and_then(|v| v.as_str())
                .unwrap_or("reviewed");
            format!("Verified from official UGREEN CONNECT {ver} · Stored securely for this Windows user")
        } else if st.unreadable {
            "Stored setup file could not be read — click Reset Cache to replace it safely".into()
        } else {
            "Not downloaded yet — checked automatically if you enroll a new charger over Bluetooth".into()
        }
    }

    pub fn download_setup_material(&mut self) {
        if self.simulated() {
            self.account_feedback = "Not available while telemetry is simulated.".into();
            return;
        }
        if !self.is_cloud_mode() {
            self.account_feedback =
                "UGREEN Cloud is off (Bluetooth mode). Switch to UGREEN Cloud to download, or use Import APK… offline.".into();
            return;
        }
        let prov = self.provisioning_dir();
        let tx = self.async_tx.clone();
        self.account_busy = true;
        self.account_feedback = "Downloading & verifying official UGREEN CONNECT package…".into();
        self.material_note = self.account_feedback.clone();
        self.rt.spawn(async move {
            let msg = match prov.download_factor(None, None).await {
                Ok(report) => {
                    if report.get("cached").and_then(|v| v.as_bool()) == Some(true) {
                        "Setup material already verified & cached (no download needed).".into()
                    } else {
                        let ver = report
                            .get("version_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let imp = report
                            .get("implementation")
                            .and_then(|v| v.as_str())
                            .unwrap_or("verified");
                        format!("Verified & cached UGREEN CONNECT {ver} ({imp}, DPAPI).")
                    }
                }
                Err(e) => e.friendly_message(),
            };
            let _ = tx.send(AsyncUiResult::SetupMaterialFinished { feedback: msg });
        });
    }

    /// The APK chosen in the file dialog of System.
    pub fn import_setup_material_apk(&mut self, path: &std::path::Path) {
        self.import_material(path);
        self.material_note = self.account_feedback.clone();
    }

    fn import_material(&mut self, path: &std::path::Path) {
        if self.simulated() {
            self.account_feedback = "Not available while telemetry is simulated.".into();
            return;
        }
        match self.provisioning_dir().import_factor(path) {
            Ok(report) => {
                let ver = report
                    .get("version_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("reviewed");
                let imp = report
                    .get("implementation")
                    .and_then(|v| v.as_str())
                    .unwrap_or("verified");
                self.account_feedback = format!(
                    "Imported & verified UGREEN CONNECT {ver} ({imp}) — cached encrypted for this Windows user."
                );
            }
            Err(e) => {
                self.account_feedback = e.friendly_message();
            }
        }
    }

    pub fn replace_unreadable_setup_material(&mut self) {
        match self.provisioning_dir().replace_unreadable_factor() {
            Ok(kept) => {
                self.account_feedback =
                    format!("Unreadable setup file set aside ({kept}); ready to download or import.");
            }
            Err(e) => {
                self.account_feedback = e.friendly_message();
            }
        }
    }

    // ------------------------------------------------------------------------- Custom Wallpaper Upload (Cloud)
    pub fn open_wallpaper_upload(&mut self) {
        self.wp_panel_open = true;
        self.wp_error_text.clear();
        if !self.is_cloud_mode() && !self.simulated() {
            self.wp_error_text = "Custom wallpaper upload requires UGREEN Cloud mode.".into();
        }
        self.sync_wallpaper_upload();
    }

    /// The wallpaper the charger reported last.
    fn reported_wallpaper(&self) -> Option<&str> {
        let ss = self.telemetry.last_state.as_ref()?.screensaver.as_ref()?;
        (!ss.wallpaper.is_empty() && ss.wallpaper != "FFFFFF").then_some(ss.wallpaper.as_str())
    }

    /// Custom wallpapers the charger lists; `None` if it has not reported a list.
    fn custom_on_charger(&self) -> Option<Vec<String>> {
        let ss = self.telemetry.last_state.as_ref()?.screensaver.as_ref()?;
        (!ss.stored.is_empty())
            .then(|| ss.stored.iter().filter(|id| builtin_name(id).is_none()).cloned().collect())
    }

    /// Move the sheet on according to what the charger reports: nothing is called stored or active before.
    fn sync_wallpaper_upload(&mut self) {
        use WallpaperUploadState::{Applied, Requested, Stored, Uploaded};
        if !matches!(self.wp_upload_state, Stored | Applied | Uploaded | Requested) {
            return;
        }
        let wid = self.wp_last_uploaded_id.clone();
        let is_active = self.reported_wallpaper().is_some_and(|w| w.eq_ignore_ascii_case(&wid));
        let under_way = self
            .display
            .setting_active(SettingKind::Appearance)
            .is_some_and(|op| matches!(&op.value, SettingValue::Appearance { wallpaper, .. } if wallpaper.eq_ignore_ascii_case(&wid)));
        let listed = self.stored_wallpapers.iter().any(|w| w.eq_ignore_ascii_case(&wid));
        let (state, text) = match self.wp_upload_state {
            Stored | Uploaded | Requested if is_active && !under_way => {
                (Applied, "The charger reports this as its wallpaper.")
            }
            Requested if !under_way => (Stored, "Stored on the charger, but not its wallpaper."),
            Applied if !is_active => (Stored, "Stored on the charger, but no longer its wallpaper."),
            Uploaded if listed => (Stored, "Stored on the charger. Set it as the wallpaper when you like."),
            _ => return,
        };
        if self.wp_upload_state == Requested && state == Stored {
            let now = self.now();
            self.wp_error_text = self.display.change_of(Control::Wallpaper, now).map(|c| c.text.clone()).unwrap_or_default();
        }
        self.wp_upload_state = state;
        self.wp_stage_text = text.into();
    }

    pub fn close_wallpaper_upload(&mut self) {
        if self.wp_busy {
            return;
        }
        self.wp_panel_open = false;
        self.wp_replace = None;
        self.wp_error_text.clear();
    }

    /// The picture chosen in the file dialog, already read on the dialog's thread.
    pub fn wallpaper_file_chosen(&mut self, path: PathBuf, picture: Result<image::RgbImage, String>) {
        if self.wp_busy || !self.wp_panel_open {
            return;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Selected image".into());
        self.wp_source_path = Some(path);
        match picture {
            Ok(rgb) => self.load_wallpaper_image_from_rgb(name, rgb),
            Err(e) => {
                self.wp_source_name = name;
                self.wp_source_image = None;
                self.wp_prepared = None;
                self.wp_preview_image = None;
                self.wp_replace = None;
                self.wp_stage_text.clear();
                self.wp_upload_state = WallpaperUploadState::Empty;
                self.wp_error_text = format!("Could not load image: {e}");
            }
        }
    }

    /// Load a decoded RGB image into the interactive 560 × 170 wallpaper composer (also used by headless tests).
    pub fn load_wallpaper_image_from_rgb(&mut self, name: String, mut rgb: image::RgbImage) {
        // Downscale huge photos once so live drag/zoom stays instant (<2 ms) while preserving crisp detail.
        let (w, h) = rgb.dimensions();
        let max_side = w.max(h);
        if max_side > 2240 {
            let scale = 2240.0 / max_side as f64;
            let nw = ((w as f64 * scale).round() as u32).max(1);
            let nh = ((h as f64 * scale).round() as u32).max(1);
            rgb = image::imageops::resize(&rgb, nw, nh, image::imageops::FilterType::Triangle);
        }
        self.wp_source_name = name;
        self.wp_source_image = Some(Arc::new(rgb));
        self.wp_adjust = WallpaperAdjust::default();
        self.wp_fit_mode = WallpaperFitMode::Fill;
        self.wp_last_uploaded_id.clear();
        self.wp_stage_text.clear();
        self.wp_error_text.clear();
        self.wp_duplicate_detected = false;
        self.reprepare_wallpaper();
    }

    pub fn set_wallpaper_fit_mode(&mut self, mode_idx: i32) {
        if self.wp_busy {
            return;
        }
        let next = if mode_idx == 1 {
            WallpaperFitMode::Fit
        } else {
            WallpaperFitMode::Fill
        };
        if self.wp_fit_mode != next {
            self.wp_fit_mode = next;
            self.wp_adjust.cx = 0.0;
            self.wp_adjust.cy = 0.0;
            self.reprepare_wallpaper();
        }
    }

    pub fn set_wallpaper_zoom(&mut self, zoom_pct: i32) {
        if self.wp_busy || self.wp_source_image.is_none() {
            return;
        }
        let z = (zoom_pct.clamp(100, 500) as f64) / 100.0;
        if (self.wp_adjust.zoom - z).abs() >= 0.005 {
            self.wp_adjust.zoom = z;
            self.reprepare_wallpaper();
        }
    }

    pub fn zoom_wallpaper_by(&mut self, steps: f32) {
        if self.wp_busy || self.wp_source_image.is_none() || !steps.is_finite() {
            return;
        }
        let factor = 1.12f64.powf(f64::from(steps));
        let next = (self.wp_adjust.zoom * factor).clamp(1.0, 5.0);
        if (next - self.wp_adjust.zoom).abs() >= 0.005 {
            self.wp_adjust.zoom = next;
            self.reprepare_wallpaper();
        }
    }

    pub fn pan_wallpaper(&mut self, dx_px: f32, dy_px: f32, frame_w_px: f32) {
        if self.wp_busy {
            return;
        }
        let Some(ref src) = self.wp_source_image else {
            return;
        };
        let (iw, ih) = src.dimensions();
        let next = pan_delta_to_source(
            iw,
            ih,
            self.wp_adjust,
            self.wp_fit_mode,
            f64::from(frame_w_px),
            f64::from(dx_px),
            f64::from(dy_px),
        );
        if (next.cx - self.wp_adjust.cx).abs() >= 0.05 || (next.cy - self.wp_adjust.cy).abs() >= 0.05
        {
            self.wp_adjust = next;
            self.reprepare_wallpaper();
        }
    }

    pub fn reset_wallpaper_crop(&mut self) {
        if self.wp_busy || self.wp_source_image.is_none() {
            return;
        }
        self.wp_adjust = WallpaperAdjust::default();
        self.wp_fit_mode = WallpaperFitMode::Fill;
        self.reprepare_wallpaper();
    }

    pub fn toggle_wallpaper_clock_preview(&mut self) {
        self.wp_clock_preview = !self.wp_clock_preview;
    }

    pub fn toggle_wallpaper_64k(&mut self) {
        if self.wp_busy {
            return;
        }
        self.wp_keep_under_64k = !self.wp_keep_under_64k;
        if self.wp_source_image.is_some() {
            self.reprepare_wallpaper();
        }
    }

    fn find_stored_duplicate_id(&self, md5_hex: &str) -> Option<String> {
        if md5_hex.is_empty() {
            return None;
        }
        if !self.wp_last_uploaded_id.is_empty()
            && self.wp_last_uploaded_md5.eq_ignore_ascii_case(md5_hex)
            && self
                .stored_wallpapers
                .iter()
                .any(|w| w.eq_ignore_ascii_case(&self.wp_last_uploaded_id))
        {
            return Some(self.wp_last_uploaded_id.clone());
        }
        self.settings
            .active_data
            .custom_wallpapers
            .iter()
            .rev()
            .find(|e| {
                e.md5.eq_ignore_ascii_case(md5_hex)
                    && self
                        .stored_wallpapers
                        .iter()
                        .any(|w| w.eq_ignore_ascii_case(&e.id))
            })
            .map(|e| e.id.to_ascii_uppercase())
    }

    fn reprepare_wallpaper(&mut self) {
        let Some(ref src) = self.wp_source_image else {
            return;
        };
        let (iw, ih) = src.dimensions();
        self.wp_adjust = self.wp_adjust.clamped_for_fit(iw, ih, self.wp_fit_mode);
        self.wp_replace = None;
        self.wp_error_text.clear();
        match prepare_wallpaper_fit(src, self.wp_adjust, self.wp_fit_mode, self.wp_keep_under_64k) {
            Ok(prep) => {
                self.wp_preview_image = Some(rgb_image_to_slint_image(&prep.screen_rgb));
                if let Some(existing_id) = self.find_stored_duplicate_id(&prep.md5_hex) {
                    self.wp_duplicate_detected = true;
                    self.wp_last_uploaded_id = existing_id.clone();
                    self.wp_upload_state = WallpaperUploadState::Stored;
                    self.wp_stage_text = "This picture is already stored on the charger. No upload is needed.".into();
                    self.sync_wallpaper_upload();
                } else {
                    self.wp_duplicate_detected = false;
                    self.wp_last_uploaded_id.clear();
                    self.wp_stage_text.clear();
                    self.wp_upload_state = WallpaperUploadState::Ready;
                }
                self.wp_prepared = Some(prep);
            }
            Err(e) => {
                self.wp_prepared = None;
                self.wp_preview_image = None;
                self.wp_upload_state = WallpaperUploadState::Empty;
                self.wp_error_text = format!("Could not prepare image: {e}");
            }
        }
    }

    pub fn apply_uploaded_wallpaper(&mut self) {
        if self.wp_busy || self.wp_upload_state != WallpaperUploadState::Stored {
            return;
        }
        let wid = self.wp_last_uploaded_id.clone();
        self.wp_error_text.clear();
        self.wp_upload_state = WallpaperUploadState::Requested;
        self.wp_stage_text = "Asked the charger to use it. Waiting for its confirmation…".into();
        self.select_wallpaper(&wid);
        // Not taken at all: the reason is shown at once
        self.sync_wallpaper_upload();
    }

    pub fn start_wallpaper_upload(&mut self) {
        self.begin_wallpaper_upload(None);
    }

    /// The owner agreed to replace what the question named.
    pub fn confirm_wallpaper_replace(&mut self) {
        if let Some(agreed) = self.wp_replace.take() {
            self.begin_wallpaper_upload(Some(agreed));
        }
    }

    pub fn cancel_wallpaper_replace(&mut self) {
        self.wp_replace = None;
    }

    fn begin_wallpaper_upload(&mut self, agreed: Option<ReplaceQuestion>) {
        if self.wp_busy || self.wp_upload_state != WallpaperUploadState::Ready {
            return;
        }
        self.wp_error_text.clear();
        let Some(ref prep) = self.wp_prepared else {
            self.wp_error_text = "Choose an image first.".into();
            return;
        };
        if let Some(existing_id) = self.find_stored_duplicate_id(&prep.md5_hex) {
            self.wp_last_uploaded_id = existing_id;
            self.wp_duplicate_detected = true;
            self.wp_upload_state = WallpaperUploadState::Stored;
            self.wp_stage_text = "This picture is already stored on the charger. No upload is needed.".into();
            self.sync_wallpaper_upload();
            return;
        }
        if !self.is_cloud_mode() {
            self.wp_error_text = "Switch to UGREEN Cloud mode to upload wallpapers.".into();
            return;
        }
        if let Some(why) = self.controls_blocked() {
            self.wp_error_text = format!("Not uploaded: {why}.");
            return;
        }
        if !self.simulated() && !self.auth_broker.snapshot().signed_in {
            self.open_sign_in_sheet_for(PendingAuthAction::UploadWallpaper, None);
            return;
        }
        // Ask before anything is sent, and again if the charger lists something else by now
        let question = match self.custom_on_charger() {
            Some(ids) if ids.is_empty() => None,
            Some(ids) => {
                let active = self.reported_wallpaper().map(|w| ids.iter().any(|id| id.eq_ignore_ascii_case(w)));
                Some(ReplaceQuestion { ids, active })
            }
            None => Some(ReplaceQuestion { ids: Vec::new(), active: None }),
        };
        if question.is_some() && question != agreed {
            self.wp_replace = question;
            return;
        }
        let may_replace = agreed.is_some();
        let Some(ref prep) = self.wp_prepared else { return };
        if self.simulated() {
            // Another id each time, as from the Cloud
            let wid = if self.stored_wallpapers.iter().any(|w| w == "D3M001") { "D3M002" } else { "D3M001" }.to_string();
            let md5_hex = prep.md5_hex.clone();
            let stored_jpeg = prep.stored_jpeg.clone();
            let cache_dir = self.paths.local_dir.join("wallpapers").join("030002");
            let _ = download_and_cache_preview_sync_write(&cache_dir, &wid, &stored_jpeg, 0);
            self.wallpaper_thumbs.remove(&wid);
            self.wallpaper_screen_rgb.remove(&wid);
            self.last_tft_cache = None;
            #[cfg(simulator)]
            self.install_simulated_wallpaper(&wid);
            self.wp_last_uploaded_id = wid;
            self.wp_last_uploaded_md5 = md5_hex;
            self.wp_upload_state = WallpaperUploadState::Uploaded;
            self.wp_stage_text = "Uploaded. Waiting for the charger to list it…".into();
            return;
        }
        let Some(gw) = self.transport.as_cloud().and_then(|c| c.lend_gateway()) else {
            self.wp_error_text = "Cloud Monitoring Link must be connected before uploading.".into();
            return;
        };
        let addr = self.settings.active_data.address.clone();
        if addr.is_empty() {
            self.wp_error_text = "No active charger configured.".into();
            return;
        }

        if let Some(cloud) = self.transport.as_cloud() {
            cloud.set_paused_for_upload(true);
        }
        self.wp_busy = true;
        self.wp_upload_state = WallpaperUploadState::Uploading;
        self.wp_error_text.clear();
        self.wp_stage_text = "Uploading to UGREEN Cloud…".into();

        let broker = self.auth_broker.clone();
        let region = self.settings.cloud_region.clone();
        let jpeg_bytes = prep.stored_jpeg.clone();
        let md5_hex = prep.md5_hex.clone();
        let stored_now = self.stored_wallpapers.clone();
        let tx = self.async_tx.clone();
        netpolicy::set_cloud_allowed(true);

        self.rt.spawn(async move {
            let managed = match broker
                .ensure_account(Some(&region), AuthPurpose::AccountOperation, None)
                .await
            {
                Ok(m) => m,
                Err(err) if err.is_session_expired() => {
                    let _ = tx.send(AsyncUiResult::AuthRequiredFor {
                        action: PendingAuthAction::UploadWallpaper,
                        reason: "Sign in to upload your custom wallpaper.".into(),
                    });
                    return;
                }
                Err(e) => {
                    let _ = tx.send(AsyncUiResult::WallpaperUploadFinished {
                        ok: false,
                        stage: None,
                        wid: String::new(),
                        md5_hex: String::new(),
                        stored_jpeg: Vec::new(),
                        duplicate_existing: false,
                        stage_text: String::new(),
                        error: format!("Account check failed: {e}"),
                    });
                    return;
                }
            };

            let pre = upload_preflight(managed.inner(), &addr, &jpeg_bytes, Some(gw.as_ref())).await;
            let preflight = match pre {
                Ok(p) => p,
                Err(err) if err.is_session_expired() => {
                    managed.sign_out();
                    let _ = tx.send(AsyncUiResult::AuthRequiredFor {
                        action: PendingAuthAction::UploadWallpaper,
                        reason: "Your UGREEN account session expired. Sign in to upload your wallpaper.".into(),
                    });
                    return;
                }
                Err(e) => {
                    managed.sign_out();
                    let _ = tx.send(AsyncUiResult::WallpaperUploadFinished {
                        ok: false,
                        stage: None,
                        wid: String::new(),
                        md5_hex: String::new(),
                        stored_jpeg: Vec::new(),
                        duplicate_existing: false,
                        stage_text: String::new(),
                        error: format!("Preflight failed: {e}"),
                    });
                    return;
                }
            };

            // The account knows of a custom wallpaper that the charger did not list
            if preflight.custom_count > 0 && preflight.duplicate_id.is_none() && !may_replace {
                managed.sign_out();
                let _ = tx.send(AsyncUiResult::WallpaperReplaceQuestion);
                return;
            }

            // Prevent accidental duplicate upload when an identical MD5 is already stored on the charger.
            if let Some(dup_id) = preflight.duplicate_id.as_ref()
                && stored_now.iter().any(|w| w.eq_ignore_ascii_case(dup_id))
            {
                managed.sign_out();
                let _ = tx.send(AsyncUiResult::WallpaperUploadFinished {
                    ok: true,
                    stage: Some(UploadStage::Installed),
                    wid: dup_id.to_ascii_uppercase(),
                    md5_hex,
                    stored_jpeg: jpeg_bytes,
                    duplicate_existing: true,
                    stage_text: "This picture is already stored on the charger. No upload is needed.".into(),
                    error: String::new(),
                });
                return;
            }

            if preflight.online == Some(false) {
                managed.sign_out();
                let _ = tx.send(AsyncUiResult::WallpaperUploadFinished {
                    ok: false,
                    stage: None,
                    wid: String::new(),
                    md5_hex: String::new(),
                    stored_jpeg: Vec::new(),
                    duplicate_existing: false,
                    stage_text: String::new(),
                    error: "Charger is currently offline in UGREEN Cloud; try again when online.".into(),
                });
                return;
            }

            let res = run_wallpaper_upload(
                managed.inner(),
                gw.as_ref(),
                &addr,
                &preflight.charger,
                &jpeg_bytes,
                2.0,
                3.0,
            )
            .await;
            managed.sign_out();

            match res {
                Ok(out) => {
                    let (ok, stage_text) = match out.stage {
                        UploadStage::Installed => (
                            true,
                            "Stored on the charger. Set it as the wallpaper when you like.".into(),
                        ),
                        UploadStage::Acknowledged => (
                            true,
                            "Uploaded, and the charger acknowledged it. Waiting for the charger to list it.".into(),
                        ),
                        UploadStage::Instructed => (
                            false,
                            "Uploaded, and the charger was told to fetch it. It has not confirmed that yet.".into(),
                        ),
                        UploadStage::Registered | UploadStage::Uploaded => (
                            false,
                            "Uploaded to UGREEN Cloud only. The charger did not get it.".into(),
                        ),
                    };
                    let _ = tx.send(AsyncUiResult::WallpaperUploadFinished {
                        ok,
                        stage: Some(out.stage),
                        wid: out.wid,
                        md5_hex,
                        stored_jpeg: jpeg_bytes,
                        duplicate_existing: false,
                        stage_text,
                        error: out.error,
                    });
                }
                Err(e) => {
                    let _ = tx.send(AsyncUiResult::WallpaperUploadFinished {
                        ok: false,
                        stage: None,
                        wid: String::new(),
                        md5_hex: String::new(),
                        stored_jpeg: Vec::new(),
                        duplicate_existing: false,
                        stage_text: String::new(),
                        error: format!("Upload failed: {e}"),
                    });
                }
            }
        });
    }

    pub fn shutdown(&mut self) {
        self.setup.cancel_background_tasks();
        let _ = self.ble_probe.stop(2.0);
        self.ble_probe_busy = false;
        let _ = self.transport.as_backend_mut().shutdown(5.0, false);
        self.trace.stop("app exit", self.now());
        self.telemetry.close();
        self.save_settings();
        self.save_appearance();
    }

    // ------------------------------------------------------------------------- Appearance & Identity Studio
    pub fn save_appearance(&mut self) {
        self.appearance.dark = self.dark;
        let _ = appearance::save(&self.appearance, &self.paths.settings_dir);
    }

    pub fn toggle_dark(&mut self) -> bool {
        self.dark = !self.dark;
        self.appearance.dark = self.dark;
        self.cached_theme_options = None;
        self.save_appearance();
        self.dark
    }

    pub fn set_viz_style(&mut self, idx: i32) {
        self.appearance.visualization = VizStyle::from_index(idx);
        self.save_appearance();
    }

    pub fn cycle_viz(&mut self) {
        let next = self.appearance.visualization.next();
        self.set_viz_style(next.index());
    }

    pub fn set_colour_theme(&mut self, idx: i32) {
        let theme = ColourTheme::from_index(idx);
        self.appearance.apply_theme(theme);
        self.appearance_feedback.clear();
        self.save_appearance();
    }

    pub fn cycle_theme(&mut self) {
        let next = self.appearance.theme.next();
        self.set_colour_theme(next.index());
    }

    pub fn set_colour_mapping(&mut self, idx: i32) {
        self.appearance.mapping = ColourMapping::from_index(idx);
        self.appearance_feedback.clear();
        self.save_appearance();
    }

    pub fn set_y_scale_mode(&mut self, idx: i32) {
        self.appearance.y_scale_mode = YAxisScaleMode::from_index(idx);
        self.y_scale_tracker.reset();
        self.y_scale_easing = false;
        self.save_appearance();
    }

    pub fn set_pixel_pitch(&mut self, pitch: i32) {
        self.appearance.pixel_pitch = pitch.clamp(3, 7) as u8;
        self.save_appearance();
    }

    pub fn toggle_reduced_motion(&mut self) {
        self.appearance.reduced_motion = !self.appearance.reduced_motion;
        self.save_appearance();
    }

    pub fn toggle_transport_history(&mut self, surface: Surface) {
        let shown = match surface {
            Surface::Dashboard => &mut self.appearance.overview_transport,
            Surface::Flyout => &mut self.appearance.flyout_transport,
        };
        *shown = !*shown;
        self.save_appearance();
    }

    /// What the connection did over the range of `window`, for the graphs.
    fn transport_history(&self, window: &crate::power_viz::overview::Window<'_>) -> TransportHistory {
        TransportHistory::new(
            window,
            self.telemetry.history.before(window.start, None),
            self.telemetry.connection.events(),
            self.telemetry.conn_state == ConnState::Connected,
        )
    }

    pub fn toggle_port_isolation(&mut self, idx: i32) {
        if idx < 0 || idx as usize >= PORT_COUNT {
            self.inspected_port = None;
        } else {
            let p = idx as usize;
            self.inspected_port = if self.inspected_port == Some(p) {
                None
            } else {
                Some(p)
            };
        }
    }

    pub fn select_colour_slot(&mut self, slot: i32) {
        self.editing_colour_slot = (slot.max(0) as usize).min(PORT_COUNT);
        self.appearance_feedback.clear();
    }

    fn slot_current_rgb(&self, slot: usize) -> (u8, u8, u8) {
        let pal = self.appearance.resolved_palette(Some(self.dark));
        if slot == 0 {
            pal.accent
        } else {
            parse_hex(&self.appearance.port_colours[(slot - 1).min(PORT_COUNT - 1)])
                .unwrap_or(pal.ports[(slot - 1).min(PORT_COUNT - 1)])
        }
    }

    /// Selects `slot` for the colour dialog of Windows: the colour it starts from and its custom colours.
    pub fn begin_colour_pick(&mut self, slot: i32) -> (Rgb, Vec<Rgb>) {
        let s = (slot.max(0) as usize).min(PORT_COUNT);
        self.editing_colour_slot = s;
        let initial = self.slot_current_rgb(s);
        let pal = self.appearance.resolved_palette(Some(self.dark));
        let mut swatches: Vec<(u8, u8, u8)> = vec![
            (92, 230, 177),
            (65, 245, 242),
            (70, 187, 255),
            (182, 152, 255),
            (255, 121, 191),
            (255, 173, 112),
            (255, 185, 92),
            (229, 237, 122),
        ];
        swatches.extend_from_slice(&pal.ports);
        (initial, swatches)
    }

    pub fn apply_colour_hex(&mut self, slot: i32, hex_raw: &str) {
        let s = (slot.max(0) as usize).min(PORT_COUNT);
        self.editing_colour_slot = s;
        if !is_valid_hex(hex_raw) {
            self.appearance_feedback = "Enter a 6-digit hex colour such as #5ce6b1.".into();
            return;
        }
        let hex = normalize_hex(hex_raw);
        if s == 0 {
            self.appearance.custom_accent = hex.clone();
            self.appearance_feedback = format!("Accent set to {hex}.");
        } else {
            let p = s - 1;
            self.appearance.port_colours[p] = hex.clone();
            const NAMES: [&str; PORT_COUNT] = ["C1", "C2", "C3", "C4", "C5", "C6", "A", "DC"];
            self.appearance_feedback = format!("{} colour set to {hex}.", NAMES[p]);
        }
        self.save_appearance();
    }

    pub fn set_icon_choice(&mut self, idx: i32) -> bool {
        let next = AppIconChoice::from_index(idx);
        let changed = self.appearance.icon_choice != next;
        self.appearance.icon_choice = next;
        self.cached_brand_icons = [None, None];
        self.last_tray_icon_key = None;
        self.save_appearance();
        changed
    }

    fn sync_planned_gap_tracking(&mut self, now: f64) {
        if self.readings_suspended() {
            self.telemetry.suspend(now);
        } else {
            self.telemetry.resume(now);
        }
    }

    /// The night schedule as it is set now, for the summary of the night.
    fn night_plan(&self, now: f64) -> NightPlan {
        let night = &self.display.night;
        let (since, end) = daily_window(night.start, night.end, &night.zone, now);
        NightPlan {
            mode: night.mode.clone(),
            dim_level: self.display.brightness.dim.map(|d| d.level),
            policy: self.settings.active_data.night_ble_policy.clone(),
            sample_min: self.settings.active_data.night_sample_min,
            inside: since.map(|start| (start, end)),
        }
    }

    fn resolved_planned_gaps(&self, window_end: f64) -> Vec<(f64, f64)> {
        self.telemetry.connection.paused(window_end).collect()
    }

    fn format_age_label(age_s: f64) -> String {
        let age = age_s.max(0.0).round() as u64;
        if age == 0 {
            "now".into()
        } else if age < 60 {
            format!("-{age}s")
        } else {
            format!("-{}m{}s", age / 60, age % 60)
        }
    }

    fn history_window_seconds(&self) -> f64 {
        match self.history_window {
            0 => 60.0,
            1 => 300.0,
            2 => 900.0,
            _ => 3600.0,
        }
    }

    pub fn current_total_watts(&self) -> f32 {
        self.telemetry
            .last_ports
            .as_ref()
            .map_or(0.0, |s| s.total_watts as f32)
    }

    /// Whether an open graph needs frames between readings: only while an automatic scale settles.
    /// Every style is static otherwise, so nothing runs for a hidden, minimised or idle window.
    pub fn needs_animation(&self) -> bool {
        self.y_scale_easing && self.appearance.visualization.supports_history_scrub() && self.flyout_open
    }

    fn effective_window_scale(win_scale: f32) -> f32 {
        if win_scale.is_finite() && win_scale >= 0.5 {
            win_scale.clamp(1.0, 2.5)
        } else {
            query_active_monitor().scale_factor.clamp(1.0, 2.5)
        }
    }

    fn resolve_adaptive_y_max(&mut self, samples: &[ChartSample], current_ports: &[f32; PORT_COUNT]) -> f32 {
        let cur = match self.inspected_port {
            Some(p) => current_ports[p.min(PORT_COUNT - 1)],
            None => current_ports.iter().sum(),
        };
        let peak = samples
            .iter()
            .filter(|s| !s.planned_gap)
            .map(|s| match self.inspected_port {
                Some(p) => s.ports[p.min(PORT_COUNT - 1)],
                None => s.total,
            })
            .fold(cur, f32::max);
        let (eff_max, _target, easing) = self.y_scale_tracker.update(
            peak,
            self.inspected_port,
            self.appearance.y_scale_mode,
            self.appearance.reduced_motion,
        );
        self.y_scale_easing = easing;
        eff_max
    }

    fn render_flyout_graph(
        &mut self,
        palette: &ResolvedPalette,
        health: UiHealth,
        window: &crate::power_viz::overview::Window<'_>,
        (logical_w, logical_h, scale): (f32, f32, f32),
    ) -> (PowerVizOutput, Option<TransportHistory>) {
        let current_ports = self.current_port_watts_array();
        let y_max = self.resolve_adaptive_y_max(window.samples, &current_ports);
        let shown = self.appearance.flyout_transport && self.appearance.visualization.supports_history_scrub();
        let transport = shown.then(|| self.transport_history(window));
        let out = render_power_viz(&PowerVizInput {
            style: self.appearance.visualization,
            palette,
            health,
            current_ports,
            samples: window.samples,
            window_start: window.start,
            window_end: window.end,
            planned_gaps: window.gaps,
            transport: transport.as_ref(),
            inspected_port: self.inspected_port,
            y_scale_mode: self.appearance.y_scale_mode,
            y_max_override: Some(y_max),
            pixel_pitch: self.appearance.pixel_pitch,
            logical_w,
            logical_h,
            scale,
        });
        (out, transport)
    }

    /// Redraw only the flyout graph, for a changed size or a settling scale.
    pub fn sync_viz_only(&mut self, flyout: Option<&QuickFlyoutWindow>) {
        let Some(f) = flyout.filter(|_| self.flyout_open) else { return };
        let health = self.ui_health();
        let pal = self.appearance.resolved_palette(Some(self.dark));
        let (samples, start, end, gaps) = self.chart_timeline();
        let window =
            crate::power_viz::overview::Window { samples: &samples, start, end, gaps: &gaps };
        let (out, transport) = self.render_flyout_graph(&pal, health, &window, Self::flyout_viewport(f));
        self.show_flyout_transport(f, transport, out.axis);
        f.set_viz_image(out.image);
        f.set_viz_y_max_text(out.y_max_label.into());
    }

    /// Size in logical pixels and scale of the graph in the flyout.
    fn flyout_viewport(win: &QuickFlyoutWindow) -> (f32, f32, f32) {
        let scale = Self::effective_window_scale(win.window().scale_factor());
        (win.get_plot_w().max(220.0), win.get_plot_h().max(96.0), scale)
    }

    /// The highest reading of the chosen range, for the two gauges.
    fn range_peak_text(samples: &[ChartSample], peak_watts: f32) -> SharedString {
        if samples.iter().any(|s| !s.planned_gap) { format!("{peak_watts:.1} W").into() } else { "—".into() }
    }

    // ------------------------------------------------------------------------- UI Projection Helpers
    fn current_port_watts_array(&self) -> [f32; PORT_COUNT] {
        let mut watts_arr = [0.0f32; PORT_COUNT];
        if let Some(snap) = &self.telemetry.last_ports {
            for (idx, r) in snap.ports.iter().enumerate().take(PORT_COUNT) {
                watts_arr[idx] = r.watts as f32;
            }
        }
        watts_arr
    }

    fn theme_palette_data(&self, pal: &ResolvedPalette, health: UiHealth) -> ThemePaletteData {
        Self::palette_data(pal, health, self.inspected_port)
    }

    fn palette_data(pal: &ResolvedPalette, health: UiHealth, port: Option<usize>) -> ThemePaletteData {
        let base_live = pal.live_ink(port);
        let eff_live = match health {
            UiHealth::Live => base_live,
            UiHealth::Stale => (245, 158, 11),
            UiHealth::Paused => (129, 140, 248),
            UiHealth::Unavailable => (244, 63, 94),
            UiHealth::Connecting => (56, 189, 248),
            UiHealth::Disconnected => pal.quiet,
        };
        // Selection colour. Health has its own colour (`live`) and must not recolour selections.
        let tint_rgb = mix_rgb(pal.glass, pal.accent, if pal.dark { 0.14 } else { 0.12 });
        ThemePaletteData {
            window_bg: ResolvedPalette::slint_color(pal.window_bg),
            surface: ResolvedPalette::slint_color(pal.surface),
            glass: ResolvedPalette::slint_color(pal.glass),
            rule: ResolvedPalette::slint_color(pal.rule),
            track: ResolvedPalette::slint_color(pal.track),
            ink: ResolvedPalette::slint_color(pal.ink),
            quiet: ResolvedPalette::slint_color(pal.quiet),
            accent: ResolvedPalette::slint_color(pal.accent),
            live: ResolvedPalette::slint_color(eff_live),
            tint: ResolvedPalette::slint_color(tint_rgb),
        }
    }

    /// The chosen application icon for the header of a window, at the exact size it is shown.
    fn brand_icon_image(&mut self, surface: Surface, scale: f32) -> slint::Image {
        let (slot, logical) = match surface {
            Surface::Flyout => (1, 24.0),
            _ => (0, 29.0),
        };
        let key = (self.appearance.icon_choice, (logical * scale).round() as u32);
        if let Some((cached, img)) = &self.cached_brand_icons[slot]
            && *cached == key
        {
            return img.clone();
        }
        let img = render_brand_icon_image(key.0, key.1);
        self.cached_brand_icons[slot] = Some((key, img.clone()));
        img
    }

    fn theme_options_data(&mut self) -> Vec<ThemeOptionData> {
        if let Some((cached_dark, ref opts)) = self.cached_theme_options
            && cached_dark == self.dark
        {
            return opts.clone();
        }
        let opts: Vec<ThemeOptionData> = ColourTheme::ALL
            .iter()
            .map(|&t| {
                let stops = ResolvedPalette::theme_swatch_stops(t, self.dark);
                let accent = ResolvedPalette::theme_accent(t, self.dark);
                ThemeOptionData {
                    id: t.index(),
                    name: t.name().into(),
                    swatch: render_theme_swatch(stops, 52, 20),
                    accent: ResolvedPalette::slint_color(accent),
                }
            })
            .collect();
        self.cached_theme_options = Some((self.dark, opts.clone()));
        opts
    }

    /// The four graph palettes, drawn once per theme.
    fn palette_swatches(&mut self) -> Vec<slint::Image> {
        use crate::appearance::GraphPalette::{Aurora, Jade, Spectrum, Sunset};
        let dark = self.dark;
        if self.cached_palette_swatches.as_ref().is_none_or(|(d, _)| *d != dark) {
            let drawn = [Aurora, Jade, Sunset, Spectrum].map(|tone| render_theme_swatch(tone.stops(dark), 88, 24));
            self.cached_palette_swatches = Some((dark, drawn.into()));
        }
        self.cached_palette_swatches.as_ref().map(|(_, v)| v.clone()).unwrap_or_default()
    }

    fn port_tiles(
        &self,
        pal: &ResolvedPalette,
        samples: &[ChartSample],
        window_start: f64,
        window_end: f64,
        render_sparks: bool,
    ) -> (Vec<PortTileData>, [f32; PORT_COUNT], f32, usize) {
        let sparks = render_sparks && self.appearance.visualization.uses_port_sparklines();
        Self::tiles_of(self.telemetry.last_ports.as_ref(), pal, sparks.then_some((samples, window_start, window_end)))
    }

    /// The eight port tiles, with a graph in each if `sparks` gives its readings.
    fn tiles_of(
        ports: Option<&x783_protocol::PortSnapshot>,
        pal: &ResolvedPalette,
        sparks: Option<(&[ChartSample], f64, f64)>,
    ) -> (Vec<PortTileData>, [f32; PORT_COUNT], f32, usize) {
        let mut all = Vec::with_capacity(PORT_COUNT);
        let mut watts_arr = [0.0f32; PORT_COUNT];
        let mut total = 0.0f32;
        let mut active_count = 0usize;

        for (idx, w_slot) in watts_arr.iter_mut().enumerate() {
            let ident = PortIdentity::for_record(idx);
            let reading = ports.and_then(|s| s.ports.get(idx));
            let (v, a, live_w, proto) = match reading {
                Some(r) => (
                    r.volts as f32,
                    r.amps as f32,
                    r.watts as f32,
                    r.protocol_name().unwrap_or_else(|| "None".into()),
                ),
                None => (0.0, 0.0, 0.0, "None".into()),
            };
            let w = live_w;
            *w_slot = w;
            total += w;
            let is_active = w > 0.05;
            if is_active {
                active_count += 1;
            }
            let max_w = port_rating(&ident.short).watts.unwrap_or(100) as f32;
            let ink = pal.port_ink(idx);
            let tongue = mix_rgb(ink, (255, 255, 255), if pal.dark { 0.28 } else { 0.20 });
            let spark = if let Some((samples, window_start, window_end)) = sparks {
                render_port_sparkline(
                    samples,
                    window_start,
                    window_end,
                    idx,
                    ink,
                    pal.rule,
                    112,
                    26,
                )
            } else {
                slint::Image::default()
            };
            let tile = PortTileData {
                index: idx as i32,
                code: ident.short.clone().into(),
                label: ident.label.into(),
                watts_text: format!("{w:.1} W").into(),
                watts_num: format!("{w:.1}").into(),
                va_text: format!("{v:.1} V · {a:.1} A").into(),
                proto: proto.into(),
                load_ratio: (w / max_w).clamp(0.0, 1.0),
                active: is_active,
                known: reading.is_some(),
                accent: ResolvedPalette::slint_color(ink),
                tongue_glow: ResolvedPalette::slint_color(tongue),
                sparkline: spark,
            };
            all.push(tile);
        }
        (all, watts_arr, total, active_count)
    }

    /// Return `(samples, window_start, window_end, planned_gaps)` using actual timestamps.
    fn chart_timeline(&self) -> (Vec<ChartSample>, f64, f64, Vec<(f64, f64)>) {
        self.chart_window(self.history_window_seconds())
    }

    fn chart_window(&self, win_s: f64) -> (Vec<ChartSample>, f64, f64, Vec<(f64, f64)>) {
        let now = self.now();
        let w_start = now - win_s;
        let planned_gaps = self.resolved_planned_gaps(now);
        let hw = self.telemetry.history.window(win_s, now);
        let samples = hw
            .timestamps
            .into_iter()
            .zip(hw.total)
            .zip(hw.ports)
            .zip(hw.acquired)
            .map(|(((ts, tot), ports), acquired)| {
                let mut arr = [0.0f32; PORT_COUNT];
                for (i, &w) in ports.iter().enumerate().take(PORT_COUNT) {
                    arr[i] = w as f32;
                }
                ChartSample {
                    timestamp: ts,
                    total: tot as f32,
                    ports: arr,
                    planned_gap: false,
                    acquired,
                    paused_from: paused_from(ts, planned_gaps.iter().copied()),
                    age_label: Self::format_age_label(now - ts),
                }
            })
            .collect();
        (samples, w_start, now, planned_gaps)
    }

    fn current_clock_strings(&self) -> (String, String, u16) {
        let ts = Timestamp::from_second(self.now() as i64).unwrap_or(Timestamp::UNIX_EPOCH);
        let dt = TimeZone::system().to_datetime(ts);
        let clock = if self.clock_24h {
            format!("{:02}:{:02}", dt.hour(), dt.minute())
        } else {
            let h12 = match dt.hour() % 12 {
                0 => 12,
                h => h,
            };
            let suf = if dt.hour() >= 12 { "PM" } else { "AM" };
            format!("{h12}:{:02} {suf}", dt.minute())
        };
        let wd = match dt.weekday() {
            jiff::civil::Weekday::Monday => "MON",
            jiff::civil::Weekday::Tuesday => "TUE",
            jiff::civil::Weekday::Wednesday => "WED",
            jiff::civil::Weekday::Thursday => "THU",
            jiff::civil::Weekday::Friday => "FRI",
            jiff::civil::Weekday::Saturday => "SAT",
            jiff::civil::Weekday::Sunday => "SUN",
        };
        let mon = match dt.month() {
            1 => "JAN",
            2 => "FEB",
            3 => "MAR",
            4 => "APR",
            5 => "MAY",
            6 => "JUN",
            7 => "JUL",
            8 => "AUG",
            9 => "SEP",
            10 => "OCT",
            11 => "NOV",
            _ => "DEC",
        };
        let date = format!("{wd}, {mon} {:02}", dt.day());
        let minute = (dt.hour() as u16) * 60 + (dt.minute() as u16);
        (clock, date, minute)
    }

    /// Measured energy of the open charging sessions, or `None` without one. The flag marks a lower
    /// bound: part of a session was not observed. (Summing no `f64` at all yields `-0.0`.)
    fn session_energy(&self) -> Option<(f64, bool)> {
        (0..PORT_COUNT)
            .filter_map(|i| self.telemetry.port_states.get(i)?.session.as_ref())
            .map(|s| (s.energy_wh, s.incomplete() || s.unmeasured_s > 0.5))
            .reduce(|a, b| (a.0 + b.0, a.1 || b.1))
    }

    /// Highest measured total within the last hour, or `None` without any reading.
    fn hour_peak_watts(&self) -> Option<f64> {
        self.telemetry
            .history
            .totals_since(self.now() - 3600.0)
            .map(|(_, w, _)| w)
            .reduce(f64::max)
    }

    /// The Session summary's sessions row. A session belongs to one port and runs from plugging in to
    /// unplugging, so it is independent of both the graph's range and the last hour.
    fn open_sessions_text(&self) -> (String, String) {
        let sessions: Vec<_> = (0..PORT_COUNT)
            .filter_map(|i| self.telemetry.port_states.get(i)?.session.as_ref())
            .collect();
        if sessions.is_empty() {
            return ("Open sessions".into(), "None".into());
        }
        let wh: f64 = sessions.iter().map(|s| s.energy_wh).sum();
        let longest = sessions.iter().map(|s| s.duration_s()).fold(0.0, f64::max);
        // A lower bound: a session was already running at the first reading, or part of it was not observed.
        let at_least = sessions.iter().any(|s| s.partial || s.incomplete() || s.unmeasured_s > 0.5);
        (
            format!("Open sessions · {}", sessions.len()),
            format!("{}{wh:.2} Wh · {}", if at_least { "≥ " } else { "" }, short_duration(longest)),
        )
    }

    /// The charger display card: what the night display does, the next change of the display, and a note for the
    /// states these two rows do not explain.
    fn display_schedule_texts(&self) -> (String, String, String) {
        let now = self.now();
        let d = &self.settings.active_data;
        let summary = match d.night_mode.as_str() {
            night::MODE_DARK => match d.night_ble_policy.as_str() {
                night::BLE_SAMPLE => format!("Screen off · reading every {} min", d.night_sample_min),
                night::BLE_CONTINUOUS => "Screen off · readings continue".into(),
                _ => "Screen off · readings pause".into(),
            },
            night::MODE_CLOCK if d.night_dim_enabled => format!("Dim clock · {}%", d.night_dim_level),
            night::MODE_CLOCK => "Clock only".into(),
            _ => "No night mode".into(),
        };
        let note = match self.display.last_change(now) {
            // The Overview offers brightness and clock too, so it also says what became of them
            Some(c) if now - c.at < 120.0 && !matches!(c.stage, ChangeStage::Sending | ChangeStage::Confirmed) => {
                c.text.clone()
            }
            _ if d.night_mode != night::MODE_OFF && self.display.night.window(now).0 => self.monitoring.reason.clone(),
            _ => String::new(),
        };
        (summary, self.next_display_change(), note)
    }

    pub fn peak_and_session_text(&self) -> String {
        let peak = self
            .hour_peak_watts()
            .map_or_else(|| "—".into(), |w| format!("{w:.1} W"));
        match self.session_energy() {
            Some((wh, partial)) => {
                format!("Peak {peak} · Session {}{wh:.2} Wh", if partial { "≥ " } else { "" })
            }
            None => format!("Peak {peak} · No open session"),
        }
    }

    fn replace_text(&self, q: &ReplaceQuestion, has_picture: bool) -> String {
        let mut text = match q.ids.len() {
            0 => "The charger may already hold a custom wallpaper. It could not be identified, so no picture of it can be shown. \
                  The upload replaces it, and it can then no longer be selected on the charger."
                .to_string(),
            1 => "The charger keeps one custom wallpaper. The upload replaces the current one, which can then no longer be \
                  selected on the charger. To use it again you would need its original image."
                .to_string(),
            n => format!(
                "The charger lists {n} custom wallpapers but is known to keep one. The upload can replace any of them, \
                 and a replaced one can no longer be selected."
            ),
        };
        if !q.ids.is_empty() && !has_picture {
            text.push_str(" There is no copy of its picture on this PC.");
        }
        text.push_str(match q.active {
            Some(true) => " It is the wallpaper in use, so the screen may show the new picture at once.",
            Some(false) => " It is not the wallpaper in use, so the screen should stay as it is.",
            None => " If it is the wallpaper in use, the screen may change at once.",
        });
        text
    }

    fn wallpaper_index(&self) -> usize {
        BUILTIN_IDS
            .iter()
            .position(|&id| id.eq_ignore_ascii_case(&self.active_wallpaper_id))
            .unwrap_or(4)
    }

    fn load_cached_wallpaper_rgb(&mut self, wid: &str) -> Option<image::RgbImage> {
        let key = wid.trim().to_ascii_uppercase();
        if !x783_protocol::valid_wallpaper_id(&key) {
            return None;
        }
        if let Some(cached) = self.wallpaper_screen_rgb.get(&key) {
            return cached.clone();
        }
        let candidates = [
            self.paths
                .local_dir
                .join("wallpapers")
                .join("030002")
                .join(format!("{key}.jpg")),
            self.paths
                .shared_lock_dir
                .join("wallpapers")
                .join("030002")
                .join(format!("{key}.jpg")),
        ];
        let mut loaded = None;
        for path in candidates {
            if !path.is_file() {
                continue;
            }
            if let Ok(rgb) = load_source_image(&path) {
                let (w, h) = rgb.dimensions();
                // UGREEN stores wallpapers rotated 170×560; rotate +90° to 560×170 landscape.
                let landscape = if h > w { as_screen(&rgb) } else { rgb };
                loaded = Some(landscape);
                break;
            }
        }
        if loaded.is_some() {
            self.wallpaper_screen_rgb.insert(key, loaded.clone());
        }
        loaded
    }

    fn cached_wallpaper_thumb(&mut self, wid: &str) -> Option<slint::Image> {
        let key = wid.trim().to_ascii_uppercase();
        if !x783_protocol::valid_wallpaper_id(&key) {
            return None;
        }
        if let Some(cached) = self.wallpaper_thumbs.get(&key) {
            return cached.clone();
        }
        let img = self
            .load_cached_wallpaper_rgb(&key)
            .map(|rgb| rgb_image_to_slint_image(&rgb));
        if img.is_some() {
            self.wallpaper_thumbs.insert(key, img.clone());
        }
        img
    }

    /// The one source for every charger display preview: wallpaper, brightness, clock and state.
    fn charger_display(&mut self) -> ChargerDisplayData {
        let now = self.now();
        let has_state = self.has_device_state();
        let (clock_text, date_text, _) = self.current_clock_strings();
        // Dark only when the charger confirmed the Screen off settings and nothing wakes it.
        let screen_off = self.telemetry.conn_state == ConnState::Connected
            && self.readings_suspended()
            && self
                .display
                .night
                .device
                .as_ref()
                .is_some_and(|d| d.key() == (night::DARK_TIMER_MIN, false));
        let key = TftCacheKey {
            wallpaper_id: self.active_wallpaper_id.to_ascii_uppercase(),
            brightness_pct: self.brightness_pct,
            screen_off,
            has_state,
        };
        let wallpaper = if has_state && !screen_off {
            self.load_cached_wallpaper_rgb(&key.wallpaper_id)
        } else {
            None
        };
        // A wallpaper that was not on disk yet is picked up as soon as it is.
        let cached = (key, wallpaper.is_some());
        if self.last_tft_cache.as_ref() != Some(&cached) || self.cached_tft.is_none() {
            self.cached_tft = Some(match wallpaper {
                Some(rgb) => render_tft_from_rgb(&rgb, self.brightness_pct),
                None => render_tft_backdrop(
                    self.wallpaper_index(),
                    &self.active_wallpaper_id,
                    self.brightness_pct,
                    screen_off,
                    has_state,
                    560,
                    170,
                ),
            });
            self.last_tft_cache = Some(cached);
        }
        let writing = self.display.setting_ops.busy()
            || self.display.brightness.in_flight.is_some()
            || self.display.night.in_flight.is_some();
        let caption = if !has_state {
            "No settings read from the charger yet".into()
        } else if writing {
            "Not confirmed yet · applying a change".into()
        } else if screen_off {
            "Expected off · not observed".into()
        } else {
            let read = self
                .telemetry
                .last_state
                .as_ref()
                .map(|st| self.seen_at(st.timestamp, now))
                .unwrap_or_default();
            if self.telemetry.conn_state == ConnState::Connected {
                format!("Reported {read} · screen not observed")
            } else {
                format!("Last known settings · read {read}")
            }
        };
        let confirmed = !writing && !screen_off && self.telemetry.conn_state == ConnState::Connected;
        let evidence = match (has_state, confirmed) {
            (false, _) => 0,
            (true, true) => 1,
            (true, false) => 2,
        };
        let caption = if self.simulated() && has_state { format!("Simulated · {caption}") } else { caption };
        ChargerDisplayData {
            image: self.cached_tft.clone().unwrap_or_default(),
            clock_text: clock_text.into(),
            date_text: date_text.into(),
            caption: caption.into(),
            evidence,
            has_state,
            clock_enabled: self.clock_enabled,
            left_aligned: self.clock_style == 1,
            screen_off,
        }
    }

    fn transport_pill_text(&self, health: UiHealth) -> String {
        let mode = if self.is_cloud_mode() { "Cloud" } else { "Bluetooth" };
        match health {
            UiHealth::Live => {
                if self.is_cloud_mode() {
                    let lat = self
                        .transport
                        .as_cloud()
                        .map_or(0.0, |c| c.stats().summary().median_ms);
                    if lat > 0.5 {
                        format!("Cloud · {lat:.0} ms")
                    } else {
                        "Cloud · Live".into()
                    }
                } else if let Some(rssi) = self.ble_rssi {
                    format!("BLE · {rssi} dBm")
                } else {
                    "Bluetooth · Live".into()
                }
            }
            UiHealth::Stale => format!("{mode} · Delayed"),
            UiHealth::Paused if self.monitoring.policy == night::BLE_SAMPLE => {
                format!("{mode} · Sampling")
            }
            UiHealth::Paused => format!("{mode} · Paused"),
            UiHealth::Unavailable => format!("{mode} · Offline"),
            UiHealth::Connecting => {
                if self.telemetry.conn_state == ConnState::Reconnecting {
                    format!("{mode} · Reconnecting")
                } else {
                    format!("{mode} · Connecting")
                }
            }
            UiHealth::Disconnected => {
                if self.settings.active().is_some() {
                    format!("{mode} · Disconnected")
                } else {
                    "Not Set Up".into()
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_hero_metrics(
        port: Option<usize>,
        paused_text: &dyn Fn() -> String,
        health: UiHealth,
        watts_arr: &[f32; PORT_COUNT],
        total: f32,
        samples: &[ChartSample],
        window_end: f64,
        planned_gaps: &[(f64, f64)],
        focus_idx: Option<usize>,
        focus_ts: Option<f64>,
    ) -> (String, String, bool, String, String, String, String) {
        const NAMES: [&str; PORT_COUNT] = ["C1", "C2", "C3", "C4", "C5", "C6", "A", "DC"];
        let no_live = matches!(
            health,
            UiHealth::Unavailable | UiHealth::Paused | UiHealth::Connecting | UiHealth::Disconnected
        );
        // Handle inspecting a timestamp inside a Stay Dark band or an unplanned gap / empty region
        if let Some(fts) = focus_ts
            && focus_idx.is_none()
        {
            let age_lbl = Self::format_age_label(window_end - fts);
            let when = if age_lbl == "now" {
                "now".to_string()
            } else {
                format!("{} ago", age_lbl.trim_start_matches('-'))
            };
            let is_planned = is_in_planned_gap(fts, planned_gaps)
                || samples.iter().any(|s| s.planned_gap && (s.timestamp - fts).abs() <= 2.5);
            let cap = if is_planned {
                format!("Readings paused · {when}")
            } else {
                format!("No sample · {when}")
            };
            let (m1l, m2l) = if port.is_none() {
                ("Load".into(), "Headroom".into())
            } else {
                ("Share".into(), "Total output".into())
            };
            return (
                cap,
                if is_planned { "Paused" } else { "—" }.into(),
                false,
                m1l,
                "—".into(),
                m2l,
                "—".into(),
            );
        }

        let focus_suffix = match focus_idx.and_then(|i| samples.get(i)) {
            Some(s) if focus_ts.is_some() => {
                let clean = s.age_label.trim_start_matches('-');
                if clean == "now" {
                    String::new()
                } else {
                    format!(" · {clean} ago")
                }
            }
            _ => String::new(),
        };
        let base_cap = match port {
            Some(p) => format!("{} output{focus_suffix}", NAMES[p.min(PORT_COUNT - 1)]),
            None => format!("Total output{focus_suffix}"),
        };
        if no_live && focus_idx.is_none() {
            let num = match health {
                UiHealth::Paused => "Paused",
                UiHealth::Connecting => "…",
                _ => "—",
            };
            let cap = match health {
                UiHealth::Paused => paused_text(),
                UiHealth::Unavailable => "Charger offline".into(),
                UiHealth::Connecting => "Syncing charger".into(),
                UiHealth::Disconnected => "Not connected".into(),
                _ => base_cap,
            };
            let (m1l, m2l) = if port.is_none() {
                ("Load".into(), "Headroom".into())
            } else {
                ("Share".into(), "Total output".into())
            };
            return (cap, num.into(), false, m1l, "—".into(), m2l, "—".into());
        }

        let w = match port {
            Some(p) => watts_arr[p.min(PORT_COUNT - 1)],
            None => total,
        };
        let cap = if health == UiHealth::Stale && focus_idx.is_none() {
            format!("{base_cap} · delayed")
        } else {
            base_cap
        };
        let (m1l, m1v, m2l, m2v) = if port.is_none() {
            let load_pct = (total / 3.0).clamp(0.0, 100.0);
            let headroom = (300.0 - total).max(0.0);
            (
                "Load".into(),
                format!("{load_pct:.1}%"),
                "Headroom".into(),
                format!("{headroom:.1} W"),
            )
        } else {
            let share = if total > 0.05 { (w * 100.0 / total).clamp(0.0, 100.0) } else { 0.0 };
            (
                "Share".into(),
                format!("{share:.1}%"),
                "Total output".into(),
                format!("{total:.1} W"),
            )
        };
        (cap, format!("{w:.1}"), true, m1l, m1v, m2l, m2v)
    }

    fn flyout_reading_age(&self, health: UiHealth, samples: &[ChartSample], end: f64) -> SharedString {
        let clock = |at, now| self.display.night.format_time(at, now);
        Self::reading_age(health, samples, end, self.settings.effective_poll_interval(), &clock)
    }

    fn reading_age(
        health: UiHealth,
        samples: &[ChartSample],
        end: f64,
        poll: f64,
        clock: &dyn Fn(f64, f64) -> String,
    ) -> SharedString {
        let cadence = crate::power_viz::overview::observed_cadence(samples).unwrap_or(poll);
        let Some(age) = samples.last().map(|s| (end - s.timestamp).max(0.0)) else {
            return SharedString::new();
        };
        match health {
            UiHealth::Paused => format!("Last reading {}", clock(end - age, end)).into(),
            UiHealth::Stale => format!("Delayed · {age:.0}s ago").into(),
            UiHealth::Live if age > cadence * 1.5 + 2.0 => format!("Waiting · {age:.0}s ago").into(),
            UiHealth::Live => format!("Updated {age:.0}s ago · ~{cadence:.0}s").into(),
            _ => SharedString::new(),
        }
    }

    fn flyout_graph_message(
        style: VizStyle,
        port: Option<usize>,
        health: UiHealth,
        samples: &[ChartSample],
    ) -> SharedString {
        if !style.supports_history_scrub() {
            return SharedString::new();
        }
        if samples.is_empty() {
            return if health as i32 >= 2 { "No readings in this range" } else { "Waiting for readings" }.into();
        }
        let idle = samples.iter().all(|s| {
            port.map_or(s.total, |p| s.ports[p.min(PORT_COUNT - 1)]) <= 0.05
        });
        if idle && health as i32 <= 1 { "No power drawn".into() } else { SharedString::new() }
    }

    /// The line below the large reading. `state` replaces it while there is no current reading.
    fn hero_note(
        health: UiHealth,
        port: Option<usize>,
        state: Option<String>,
        tiles: &[PortTileData],
        active: usize,
    ) -> String {
        let note = if let Some(state) = state {
            state
        } else if let Some(p) = port {
            let tile = &tiles[p.min(PORT_COUNT - 1)];
            let va = tile.va_text.as_str();
            if !tile.active {
                format!("{} · Idle", tile.code)
            } else if tile.proto.is_empty() || tile.proto == "None" {
                format!("{} · {va}", tile.code)
            } else {
                format!("{} · {} · {va}", tile.code, tile.proto)
            }
        } else {
            match active {
                0 => "All ports idle".into(),
                1 => "1 active port".into(),
                n => format!("{n} active ports"),
            }
        };
        if health == UiHealth::Stale { format!("{note} · delayed") } else { note }
    }

    /// The line below the large reading of the Overview, whose title already names the port.
    fn overview_note(
        health: UiHealth,
        port: Option<usize>,
        state: Option<String>,
        tiles: &[PortTileData],
        active: usize,
    ) -> String {
        let note = if let Some(state) = state {
            state
        } else if let Some(p) = port {
            let tile = &tiles[p];
            if !tile.active {
                "Idle".to_owned()
            } else if tile.proto.is_empty() || tile.proto == "None" {
                tile.va_text.to_string()
            } else {
                format!("{} · {}", tile.proto, tile.va_text)
            }
        } else {
            match active {
                0 => "All ports idle".into(),
                1 => "1 active port".into(),
                n => format!("{n} active ports"),
            }
        };
        if health == UiHealth::Stale { format!("{note} · delayed") } else { note }
    }

    /// The line below the port tiles for a selected port.
    fn port_summary(tile: &PortTileData, no_reading: bool) -> String {
        if no_reading {
            format!("{} · No current reading", tile.label)
        } else if !tile.active {
            format!("{} · Idle", tile.label)
        } else if tile.proto.is_empty() || tile.proto == "None" {
            format!("{} · {} · {}", tile.label, tile.va_text, tile.watts_text)
        } else {
            format!("{} · {} · {} · {}", tile.label, tile.va_text, tile.watts_text, tile.proto)
        }
    }

    /// The running scenario, so that simulated readings are never taken for real ones.
    fn simulation_name(&self) -> SharedString {
        #[cfg(simulator)]
        if let Some(e) = self.simulation() {
            return e.scenario.label().into();
        }
        SharedString::new()
    }

    pub fn sync_flyout(&mut self, win: &QuickFlyoutWindow) {
        let health = self.ui_health();
        let has_state = self.has_device_state();
        let pal = self.appearance.resolved_palette(Some(self.dark));
        let pal_data = self.theme_palette_data(&pal, health);
        let (samples, w_start, w_end, planned_gaps) = self.chart_timeline();
        let (all_ports, watts_arr, total, active_count) =
            self.port_tiles(&pal, &samples, w_start, w_end, true);
        let (cap, num, has_u, m1l, m1v, m2l, m2v) = Self::compute_hero_metrics(
            self.inspected_port,
            &|| self.suspended_short_text(),
            health,
            &watts_arr,
            total,
            &samples,
            w_end,
            &planned_gaps,
            None,
            None,
        );

        win.set_dark(self.dark);
        win.set_pal(pal_data);
        win.set_pinned(self.pinned);
        win.set_selected_port(self.inspected_port.map_or(-1, |p| p as i32));
        win.set_health(health as i32);
        win.set_has_device_state(has_state);
        win.set_dev_badge(self.paths.instance_badge.clone().into());
        win.set_simulated(self.simulated());
        win.set_simulation_name(self.simulation_name());
        win.set_build_version(format!("v{APP_VERSION}").into());
        win.set_viz_style(self.appearance.visualization.index());
        win.set_viz_name(self.appearance.visualization.name().into());
        win.set_theme_name(self.appearance.theme.name().into());
        win.set_theme_swatch(render_theme_swatch(pal.stops, 64, 20));
        let scale = Self::effective_window_scale(win.window().scale_factor());
        win.set_brand_icon(self.brand_icon_image(Surface::Flyout, scale));
        win.set_history_window(self.history_window);
        win.set_y_scale_mode(self.appearance.y_scale_mode.index());

        win.set_hero_caption(cap.clone().into());
        win.set_hero_watts_num(num.into());
        win.set_hero_has_unit(has_u);
        win.set_hero_unit_accent(
            self.inspected_port
                .and_then(|p| all_ports.get(p))
                .map_or_else(|| ResolvedPalette::slint_color(pal.accent), |t| t.accent),
        );
        win.set_metric1_label(m1l.into());
        win.set_metric1_val(m1v.into());
        win.set_metric2_label(m2l.into());
        win.set_metric2_val(m2v.into());
        win.set_transport_pill_text(self.transport_pill_text(health).into());

        win.set_reading_age(self.flyout_reading_age(health, &samples, w_end));
        let no_live_numbers = matches!(
            health,
            UiHealth::Unavailable | UiHealth::Paused | UiHealth::Connecting | UiHealth::Disconnected
        );
        win.set_hero_note(
            Self::hero_note(health, self.inspected_port, no_live_numbers.then_some(cap), &all_ports, active_count).into(),
        );
        win.set_selected_summary_text(match self.inspected_port {
            Some(p) => Self::port_summary(&all_ports[p.min(PORT_COUNT - 1)], no_live_numbers).into(),
            None if health == UiHealth::Paused => self.monitoring.reason.clone().into(),
            None => self.peak_and_session_text().into(),
        });

        win.set_display_summary_text(if !has_state {
            "Waiting for charger state".into()
        } else {
            let night_lbl = self.night_display_name();
            format!(
                "{}% · {} · {night_lbl}",
                self.brightness_pct,
                self.wallpaper_name(&self.active_wallpaper_id),
            )
            .into()
        });

        win.set_active_mode(self.active_mode);
        let (mode, name) = self.mode_question(Surface::Flyout);
        win.set_confirm_mode(mode);
        win.set_confirm_mode_name(name);
        win.set_mode_status_text(self.mode_status_text.clone().into());
        win.set_mode_busy(self.mode_busy);
        win.set_mode_write_allowed(self.mode_write_allowed());
        win.set_ports(ModelRc::new(VecModel::from(all_ports)));

        let window = crate::power_viz::overview::Window {
            samples: &samples, start: w_start, end: w_end, gaps: &planned_gaps,
        };
        let (out, transport) = self.render_flyout_graph(&pal, health, &window, Self::flyout_viewport(win));
        self.show_flyout_transport(win, transport, out.axis);
        win.set_viz_peak_text(Self::range_peak_text(&samples, out.peak_watts));
        win.set_viz_image(out.image);
        win.set_viz_y_max_text(out.y_max_label.into());
        win.set_graph_message(Self::flyout_graph_message(
            self.appearance.visualization, self.inspected_port, health, &samples,
        ));
    }

    pub fn sync_dashboard(&mut self, win: &FullDashboardWindow) {
        let health = self.ui_health();
        let has_state = self.has_device_state();
        let pal = self.overview_palette();
        let pal_data = self.theme_palette_data(&pal, health);
        let flyout_pal = self.appearance.resolved_palette(Some(self.dark));
        let (samples, w_start, w_end, planned_gaps) = self.chart_timeline();
        let (focus_idx, focus_ts) = (None, None);
        let (all_ports, watts_arr, total, active_count) =
            self.port_tiles(&pal, &samples, w_start, w_end, false);
        let (cap, num, has_u, m1l, m1v, m2l, m2v) = Self::compute_hero_metrics(
            self.inspected_port,
            &|| self.suspended_short_text(),
            health,
            &watts_arr,
            total,
            &samples,
            w_end,
            &planned_gaps,
            focus_idx,
            focus_ts,
        );

        win.set_window_title(format!("{APP_NAME} v{APP_VERSION}{}", self.paths.instance_badge).into());
        win.set_build_version(format!("v{APP_VERSION}").into());
        win.set_dev_badge(self.paths.instance_badge.clone().into());
        win.set_build_profile_text(
            format!(
                "Build v{APP_VERSION} ({SOURCE_DIGEST}, {}) · Profile: {}",
                self.paths.build_kind.as_str(),
                self.paths.settings_dir.display()
            )
            .into(),
        );
        win.set_is_demo(self.simulated());
        win.set_simulation_name(self.simulation_name());
        #[cfg(simulator)]
        self.sync_simulator(win);
        win.set_has_device_state(has_state);
        win.set_autostart_editable(self.autostart_editable());
        win.set_dark(self.dark);
        win.set_pal(pal_data);
        win.set_selected_port(self.inspected_port.map_or(-1, |p| p as i32));
        win.set_health(health as i32);
        win.set_transport_idx(if self.is_cloud_mode() { 0 } else { 1 });
        win.set_connected(self.telemetry.conn_state == ConnState::Connected);
        win.set_history_window(self.history_window);

        // Visualisation, Colour Studio & Identity state
        win.set_viz_style(self.appearance.visualization.index());
        win.set_viz_name(self.appearance.visualization.name().into());
        win.set_graph_style(self.appearance.overview_style as i32);
        win.set_graph_palette(self.appearance.graph_palette as i32);
        let palette_swatches = self.palette_swatches();
        update_rows(win.get_palette_swatches(), palette_swatches, |m| win.set_palette_swatches(m));
        win.set_theme_id(self.appearance.theme.index());
        win.set_theme_name(self.appearance.theme.name().into());
        win.set_theme_swatch_image(render_theme_swatch(flyout_pal.stops, 64, 20));
        win.set_colour_mapping(self.appearance.mapping.index());
        win.set_y_scale_mode(self.appearance.y_scale_mode.index());
        win.set_pixel_pitch(i32::from(self.appearance.pixel_pitch));
        win.set_reduced_motion(self.appearance.reduced_motion);
        win.set_overview_transport(self.appearance.overview_transport);
        win.set_flyout_transport(self.appearance.flyout_transport);
        win.set_icon_choice(self.appearance.icon_choice.index());
        let scale = Self::effective_window_scale(win.window().scale_factor());
        win.set_brand_icon_image(self.brand_icon_image(Surface::Dashboard, scale));

        // What only one page shows is prepared while that page is open. Changing the page syncs again.
        let tab = win.get_active_tab();
        if tab == 1 {
            let theme_opts = self.theme_options_data();
            update_rows(win.get_theme_options(), theme_opts, |m| win.set_theme_options(m));
        }

        const SLOT_LABELS: [&str; PORT_COUNT + 1] =
            ["Accent", "C1", "C2", "C3", "C4", "C5", "C6", "A", "DC"];
        let colour_slots: Vec<ColourSlotData> = (0..=PORT_COUNT)
            .map(|slot| {
                let rgb = self.slot_current_rgb(slot);
                let (shown, changed) = match slot.checked_sub(1) {
                    Some(p) => {
                        let default = appearance::DEFAULT_PORT_HEX[p];
                        (flyout_pal.ports[p], !self.appearance.port_colours[p].eq_ignore_ascii_case(default))
                    }
                    None => (flyout_pal.accent, !self.appearance.custom_accent.is_empty()),
                };
                ColourSlotData {
                    slot: slot as i32,
                    label: SLOT_LABELS[slot].into(),
                    hex: format_hex(rgb).into(),
                    swatch: ResolvedPalette::slint_color(rgb),
                    shown: ResolvedPalette::slint_color(shown),
                    changed,
                }
            })
            .collect();
        let edit_slot = self.editing_colour_slot.min(PORT_COUNT);
        win.set_editing_colour_slot(edit_slot as i32);
        win.set_appearance_feedback(self.appearance_feedback.clone().into());
        update_rows(win.get_colour_slots(), colour_slots, |m| win.set_colour_slots(m));

        let no_live_numbers = matches!(
            health,
            UiHealth::Unavailable | UiHealth::Paused | UiHealth::Connecting | UiHealth::Disconnected
        );
        win.set_overview_sub(
            Self::overview_note(health, self.inspected_port, no_live_numbers.then_some(cap), &all_ports, active_count).into(),
        );
        win.set_load_ratio(if no_live_numbers {
            0.
        } else {
            (total / 300.).clamp(0., 1.)
        });
        win.set_load_text(if no_live_numbers {
            "—".into()
        } else {
            format!("{:.1}%", total / 3.).into()
        });
        win.set_free_text(if no_live_numbers {
            "—".into()
        } else {
            format!("{:.1} W free", (300. - total).max(0.)).into()
        });
        win.set_mode_name(if has_state && (0..=3).contains(&self.active_mode) {
            MODE_LABELS[self.active_mode as usize].into()
        } else {
            "—".into()
        });

        win.set_hero_watts_num(num.into());
        win.set_hero_has_unit(has_u);
        win.set_metric1_label(m1l.into());
        win.set_metric1_val(m1v.into());
        win.set_metric2_label(m2l.into());
        win.set_metric2_val(m2v.into());
        let pill = self.transport_pill_text(health);
        win.set_transport_pill_short(pill.replace("Bluetooth", "BLE").into());
        win.set_transport_pill_text(pill.into());

        // Contextual outage/pause banner (never fires red during normal connecting or clean unconfigured state)
        let banner = if health == UiHealth::Paused {
            self.monitoring.reason.clone()
        } else if health == UiHealth::Unavailable
            && self.is_cloud_mode()
            && self.settings.active().is_some()
        {
            let h = self.cloud_health();
            let ch = connectivity::cloud_channel(
                true,
                self.telemetry.conn_state.as_str(),
                h.as_ref(),
                self.now(),
                35.0,
            );
            let inet = connectivity::internet_channel(
                connectivity::WIN_ONLINE,
                true,
                h.as_ref(),
                self.now(),
            );
            let ble = connectivity::bluetooth_channel(
                true,
                "Disconnected",
                "",
                self.last_probe.as_ref(),
                self.ble_probe_busy,
                self.now(),
                false,
            );
            let expl = connectivity::explain_outage(&ch, &inet, &ble);
            if expl.is_empty() {
                "Charger appears offline in UGREEN Cloud — check nearby Bluetooth or inspect Devices.".into()
            } else {
                expl
            }
        } else {
            String::new()
        };
        win.set_outage_banner_text(banner.into());

        if let Some(tile) = self.inspected_port.and_then(|p| all_ports.get(p)) {
            win.set_selected_port_accent(tile.accent);
            win.set_selected_port_title(tile.label.clone());
        }

        // Charging Mode
        win.set_active_mode(self.active_mode);
        let (mode, name) = self.mode_question(Surface::Dashboard);
        win.set_confirm_mode(mode);
        win.set_confirm_mode_name(name);
        win.set_mode_status_text(self.mode_status_text.clone().into());
        win.set_mode_busy(self.mode_busy);
        win.set_mode_write_allowed(self.mode_write_allowed());

        // Charger display on the Overview. The Display & Night page is filled by `sync_display_night`
        win.set_brightness_pct(i32::from(self.brightness_pct));
        win.set_clock_enabled(self.clock_enabled);
        win.set_clock_style(self.clock_style);
        let (night_summary, next_change, note) = self.display_schedule_texts();
        win.set_night_summary(night_summary.into());
        win.set_next_display_change(next_change.into());
        win.set_display_note(note.into());
        win.set_controls_ready(self.controls_blocked().is_none());

        // Devices & Account (R5.2 separated 2-card auth + recovery banner + Sign-In Sheet)
        let acc = self.auth_broker.snapshot();
        win.set_account_signed_in(acc.signed_in);
        win.set_account_has_email_hint(!acc.email.is_empty());
        win.set_account_evicted(acc.ended == AccountEndedReason::EvictedByOtherSignIn);
        win.set_account_headline_text(acc.status_headline().into());
        win.set_account_detail_text(acc.status_detail().into());
        win.set_account_busy(self.account_busy);

        let cloud_health = self.cloud_health();
        let gw_healthy = self.is_cloud_gateway_healthy();
        let gw_needs_reconnect = self.is_cloud_mode()
            && !self.simulated()
            && (!gw_healthy
                || cloud_health
                    .as_ref()
                    .is_some_and(|h| h.signin_required));
        win.set_gateway_healthy(gw_healthy);
        win.set_gateway_needs_reconnect(gw_needs_reconnect);

        let mon_status = if self.is_cloud_mode() {
            match health {
                UiHealth::Live => "Connected · Online in UGREEN Cloud".into(),
                UiHealth::Paused => format!("Connected · {}", self.suspended_short_text()),
                UiHealth::Stale => "Connected · Readings delayed".into(),
                UiHealth::Connecting => {
                    if self.telemetry.conn_state == ConnState::Connected {
                        "Connected · Waiting for first reading".into()
                    } else {
                        format!("UGREEN Cloud · {}", self.telemetry.conn_state.as_str())
                    }
                }
                UiHealth::Disconnected => {
                    if gw_needs_reconnect && self.settings.active().is_some() {
                        "Cloud Monitoring Link needs reconnection".into()
                    } else if self.settings.active().is_some() {
                        "Disconnected (ready to connect)".into()
                    } else {
                        "No charger linked yet".into()
                    }
                }
                UiHealth::Unavailable => {
                    if cloud_health
                        .as_ref()
                        .and_then(|h| h.problem.as_ref())
                        .is_some_and(|p| p.kind == P_OFFLINE)
                    {
                        "Charger offline in UGREEN Cloud (session retained)".into()
                    } else if gw_needs_reconnect {
                        "Cloud Monitoring Link needs reconnection".into()
                    } else {
                        format!("UGREEN Cloud · {}", self.telemetry.conn_state.as_str())
                    }
                }
            }
        } else {
            match health {
                UiHealth::Live => match self.ble_rssi {
                    Some(r) => format!("Connected via Bluetooth ({r} dBm)"),
                    None => "Connected via Bluetooth".into(),
                },
                UiHealth::Paused => {
                    format!("Connected via Bluetooth · {}", self.suspended_short_text())
                }
                UiHealth::Stale => "Bluetooth · Reading delayed".into(),
                UiHealth::Connecting => "Connecting over Bluetooth...".into(),
                UiHealth::Disconnected => {
                    if self.settings.active().is_some() {
                        "Disconnected (ready to connect)".into()
                    } else {
                        "No charger configured yet".into()
                    }
                }
                UiHealth::Unavailable => {
                    format!("Bluetooth · {}", self.telemetry.conn_state.as_str())
                }
            }
        };
        win.set_monitoring_status_text(mon_status.into());

        let gw_status_text = if self.is_cloud_mode() {
            match self
                .transport
                .as_cloud()
                .and_then(|c| c.stored_session())
            {
                Some(s) => {
                    if s.gateway.renewable() {
                        format!(
                            "Automatic renewal active ({})",
                            region_label(&s.region),
                        )
                    } else {
                        format!(
                            "Linked ({} · manual sign-in needed when expired)",
                            region_label(&s.region),
                        )
                    }
                }
                None => "Not linked yet — sign in once to establish Cloud link".into(),
            }
        } else if !self.unreleased_ble_reason.is_empty() {
            self.unreleased_ble_reason.clone()
        } else {
            "Direct Bluetooth (offline · no internet used)".into()
        };
        win.set_gateway_status_text(gw_status_text.into());

        let mon_activity = if health == UiHealth::Paused {
            self.monitoring.reason.clone()
        } else if let Some(ref snap) = self.telemetry.last_ports {
            let age = (self.now() - snap.timestamp).max(0.0).round() as u64;
            let night_lbl = self.night_display_name();
            format!(
                "Updated {age} s ago · {:.1} W total · {night_lbl}",
                snap.total_watts
            )
        } else if health == UiHealth::Connecting {
            "Waiting for first charger reading...".into()
        } else {
            "No live readings yet".into()
        };
        win.set_monitoring_telemetry_text(mon_activity.into());

        // Top contextual recovery banner priority: 1=Pending Journal, 2=Gateway Needs Auth, 3=Charger Offline
        let (rec_kind, rec_title, rec_detail) = if self.pending_journal_banner {
            (
                1,
                "An earlier charger setup did not finish".to_string(),
                "Check setup status read-only against UGREEN Cloud before retrying so no writes are duplicated.".to_string(),
            )
        } else if gw_needs_reconnect && !self.settings.active_data.address.is_empty() {
            (
                2,
                "Cloud Monitoring Link needs reconnection".to_string(),
                if acc.signed_in {
                    "Your UGREEN account is already signed in — click Reconnect Cloud to restore live monitoring with zero password prompt.".to_string()
                } else {
                    "Click Reconnect Cloud to sign in once and restore your Cloud Monitoring Link.".to_string()
                },
            )
        } else if self.is_cloud_mode()
            && !self.simulated()
            && cloud_health
                .as_ref()
                .and_then(|h| h.problem.as_ref())
                .is_some_and(|p| p.kind == P_OFFLINE)
        {
            (
                3,
                "Charger appears offline in UGREEN Cloud".to_string(),
                "Your Cloud session is retained. Run a listen-only Bluetooth check to see if the charger is advertising nearby, or switch to Local Bluetooth.".to_string(),
            )
        } else {
            (0, String::new(), String::new())
        };
        win.set_recovery_banner_kind(rec_kind);
        win.set_recovery_banner_title(rec_title.into());
        win.set_recovery_banner_detail(rec_detail.into());
        win.set_recovery_busy(self.recovery_busy);

        win.set_account_feedback_text(self.account_feedback.clone().into());
        win.set_setup_material_note(self.material_note.clone().into());

        let factor_st = self.provisioning_dir().factor_status();
        win.set_setup_material_ready(factor_st.ready);
        win.set_setup_material_unreadable(factor_st.unreadable);
        win.set_setup_material_text(self.setup_material_summary().into());

        match self.settings.active() {
            Some(p) => {
                win.set_has_configured_charger(true);
                win.set_configured_charger_name(p.name.clone().into());
                win.set_configured_charger_meta(
                    format!(
                        "UGREEN Nexode Pro 300W (X783) · {} · {}",
                        if self.is_cloud_mode() {
                            "UGREEN Cloud"
                        } else {
                            "Local Bluetooth"
                        },
                        p.data.address
                    )
                    .into(),
                );
            }
            None => {
                win.set_has_configured_charger(false);
                win.set_configured_charger_name("No charger configured".into());
                win.set_configured_charger_meta(
                    "Refresh your UGREEN account list below to connect an existing X783, or switch to Local Bluetooth.".into(),
                );
            }
        }
        win.set_account_devices(ModelRc::new(VecModel::from(self.account_devices.clone())));
        let eff_inv_state = if !acc.signed_in && self.account_devices.is_empty() && !self.inventory_inflight {
            InventoryState::Unauthenticated
        } else {
            self.inventory_state
        };
        win.set_inventory_state(eff_inv_state as i32);
        win.set_inventory_refreshing(self.inventory_inflight);
        win.set_inventory_error_text(self.inventory_error.clone().into());
        let inv_meta = if self.inventory_inflight {
            if self.account_devices.is_empty() {
                "Loading…".into()
            } else {
                "Updating…".into()
            }
        } else if let Some(loaded_at) = self.inventory_loaded_at {
            let age_s = loaded_at.elapsed().as_secs();
            if age_s < 10 {
                "Updated just now".into()
            } else if age_s < 60 {
                format!("Updated {age_s}s ago")
            } else {
                format!("Updated {}m ago", age_s / 60)
            }
        } else if self.inventory_from_cache && !self.account_devices.is_empty() {
            if !self.is_cloud_mode() {
                "Cached · Bluetooth mode".into()
            } else {
                "Cached".into()
            }
        } else if acc.signed_in && !self.is_cloud_mode() && !self.simulated() {
            "Offline (Bluetooth mode)".into()
        } else {
            String::new()
        };
        win.set_inventory_meta_text(inv_meta.into());

        // Inline confirmation states
        win.set_confirm_forget_account(self.confirm_forget_account);
        win.set_confirm_remove_local(self.confirm_remove_local);
        win.set_confirm_unbind_serial(self.confirm_unbind_serial.clone().into());
        win.set_confirm_unbind_name(self.confirm_unbind_name.clone().into());

        // Unified Single Sign-In Sheet state (+ one-shot email/region prefill)
        if let Some(reg) = self.signin_prefill_region.take() {
            win.set_account_region(reg.into());
        }
        if let Some(em) = self.signin_prefill_email.take() {
            win.set_account_email_input(em.into());
        }
        win.set_signin_sheet_open(self.signin_sheet_open);
        win.set_signin_sheet_context(self.signin_sheet_context.clone().into());
        win.set_signin_sheet_busy(self.signin_sheet_busy);
        win.set_signin_sheet_error(self.signin_sheet_error.clone().into());

        // Custom Wallpaper Upload overlay state
        win.set_wp_panel_open(self.wp_panel_open);
        win.set_wp_source_name(self.wp_source_name.clone().into());
        win.set_wp_keep_under_64k(self.wp_keep_under_64k);
        win.set_wp_busy(self.wp_busy);
        win.set_wp_upload_state(self.wp_upload_state as i32);
        win.set_wp_fit_mode(if self.wp_fit_mode == WallpaperFitMode::Fit { 1 } else { 0 });
        win.set_wp_zoom_pct((self.wp_adjust.zoom * 100.0).round().clamp(100.0, 500.0) as i32);
        win.set_wp_clock_preview(self.wp_clock_preview);
        win.set_wp_duplicate_detected(self.wp_duplicate_detected);
        win.set_wp_replace_open(self.wp_replace.is_some());
        if let Some(q) = self.wp_replace.clone() {
            let picture = q.ids.first().and_then(|id| self.cached_wallpaper_thumb(id));
            win.set_wp_replace_text(self.replace_text(&q, picture.is_some()).into());
            win.set_wp_replace_has_image(picture.is_some());
            win.set_wp_replace_image(picture.unwrap_or_default());
        }
        win.set_wp_stage_text(self.wp_stage_text.clone().into());
        win.set_wp_error_text(self.wp_error_text.clone().into());
        win.set_wp_last_uploaded_id(self.wp_last_uploaded_id.clone().into());
        if let Some(ref prep) = self.wp_prepared {
            win.set_wp_has_prepared(true);
            let kb = prep.stored_jpeg.len() as f64 / 1024.0;
            let fit_lbl = if self.wp_fit_mode == WallpaperFitMode::Fit {
                "Fit"
            } else {
                "Fill"
            };
            let diag = if !self.wp_last_uploaded_id.is_empty() {
                format!(
                    "560 × 170 ({fit_lbl}) · {kb:.1} KB · JPEG Q{} · Diagnostics ID: {}",
                    prep.quality, self.wp_last_uploaded_id
                )
            } else {
                format!(
                    "560 × 170 ({fit_lbl}) · {kb:.1} KB · JPEG Q{} · Ready to upload",
                    prep.quality
                )
            };
            win.set_wp_diag_text(diag.clone().into());
            win.set_wp_prep_meta(diag.into());
            if let Some(ref img) = self.wp_preview_image {
                win.set_wp_preview_image(img.clone());
            }
        } else {
            win.set_wp_has_prepared(false);
            win.set_wp_diag_text(SharedString::new());
            win.set_wp_prep_meta(
                "Choose a PNG, JPG, WebP, or BMP image — drag to reposition and zoom inside the 560 × 170 frame.".into(),
            );
        }

        // System & Diagnostics
        win.set_ble_probe_busy(self.ble_probe_busy);
        win.set_ble_probe_result(self.ble_probe_result.clone().into());
        win.set_mode_ble_allowed(self.settings.mode_control_enabled);
        win.set_mode_cloud_allowed(self.settings.cloud_mode_control_enabled);
        win.set_auto_connect(self.settings.auto_connect);
        win.set_auto_reconnect(self.settings.auto_reconnect);
        win.set_minimize_to_tray(self.settings.minimize_to_tray);
        win.set_close_to_tray(self.settings.close_to_tray);
        win.set_start_minimized(self.settings.start_minimized);
        win.set_start_with_windows(self.settings.autostart_enabled);
        // Reads the registry
        if tab == 4 {
            let owner_txt = if !self.autostart_editable() {
                "Test build — Windows startup entry preserved".to_string()
            } else {
                match inspect_owner() {
                    AutostartOwner::None => "Not configured in Windows Run".into(),
                    AutostartOwner::ThisCopy(_) => "Owned by this installed copy".into(),
                    AutostartOwner::OtherCopy { target_exists, .. } => {
                        if target_exists {
                            "Owned by another installed copy".into()
                        } else {
                            "Stale Run entry (target missing)".into()
                        }
                    }
                }
            };
            win.set_autostart_owner_text(owner_txt.into());
        }
        win.set_csv_logging(self.settings.csv_enabled);
        win.set_csv_dir_text(self.settings.csv_dir.clone().into());
        win.set_logs_dir_text(self.paths.log_dir().to_string_lossy().into_owned().into());
        let mcu = self
            .telemetry
            .last_state
            .as_ref()
            .and_then(|s| s.mcu_version)
            .map(|v| format!("MCU {v}"))
            .unwrap_or_else(|| "MCU —".into());
        win.set_firmware_text(mcu.into());
        win.set_trace_active(self.trace.active());
        win.set_trace_status_text(if self.trace.active() {
            "Recording".into()
        } else {
            "Idle".into()
        });
        win.set_frame_log_paused(self.activity.paused());
        if win.get_active_tab() == 4 {
            win.set_diagnostics_text(self.diagnostics_text().into());
            win.set_frame_log_text(self.activity.view_text().into());
        }

        // Images & Live Power Delivery Visualisation (1:1 responsive viewport & exact window DPI!)
        update_rows(win.get_ports(), all_ports, |m| win.set_ports(m));

        if win.get_active_tab() == 0 {
            self.sync_overview(win, &pal, crate::power_viz::overview::Window {
                samples: &samples, start: w_start, end: w_end, gaps: &planned_gaps,
            }, scale);
        }

        self.sync_studio(win);

        win.set_charger_display(self.charger_display());
        self.sync_display_night(win);
    }

    pub fn sync_tray(&mut self, tray: &AppTrayIcon) {
        let health = self.ui_health();
        let total = self
            .telemetry
            .last_ports
            .as_ref()
            .map_or(0.0, |s| s.total_watts as f32);
        let size = crate::win_platform::tray_icon_px();
        let key = (self.appearance.icon_choice.index(), health, TrayLoad::of(total), size);
        if self.last_tray_icon_key != Some(key) {
            tray.set_tray_icon(render_dynamic_tray_image(
                self.appearance.icon_choice,
                size,
                total,
                health,
            ));
            self.last_tray_icon_key = Some(key);
        }
        let status = match health {
            UiHealth::Live => format!("UGREEN X783 v{APP_VERSION} · {total:.1} W · Live"),
            UiHealth::Stale => format!("UGREEN X783 v{APP_VERSION} · {total:.1} W · Delayed"),
            UiHealth::Paused => {
                format!("UGREEN X783 v{APP_VERSION} · {}", self.suspended_short_text())
            }
            UiHealth::Unavailable => format!("UGREEN X783 v{APP_VERSION} · Offline"),
            UiHealth::Connecting => format!("UGREEN X783 v{APP_VERSION} · Connecting..."),
            UiHealth::Disconnected => format!("UGREEN X783 v{APP_VERSION} · Disconnected"),
        };
        let status = if self.simulated() { format!("SIMULATED · {status}") } else { status };
        tray.set_status_line(status.clone().into());
        tray.set_tray_tooltip(format!("{status}{}", self.paths.instance_badge).into());
        tray.set_flyout_open(self.flyout_open);
        tray.set_dashboard_open(self.dashboard_open);
        tray.set_connected(self.telemetry.conn_state == ConnState::Connected);
        tray.set_dark(self.dark);
        tray.set_night_mode(self.settings.active_data.night_mode.clone().into());
        tray.set_clock_name(self.clock_mode_name().into());
    }

    pub fn sync_tray_menu(&mut self, menu: &TrayMenuWindow) {
        let health = self.ui_health();
        let pal = self.overview_palette();
        let pal_data = self.theme_palette_data(&pal, health);
        let total = self
            .telemetry
            .last_ports
            .as_ref()
            .map_or(0.0, |s| s.total_watts as f32);
        let title = match health {
            UiHealth::Live => format!("Live · {total:.1} W"),
            UiHealth::Stale => format!("Delayed · {total:.1} W"),
            UiHealth::Paused => self.suspended_short_text(),
            UiHealth::Unavailable => "Charger Offline".into(),
            UiHealth::Connecting => "Connecting...".into(),
            UiHealth::Disconnected => "Disconnected".into(),
        };
        let subtitle = format!(
            "{}Nexode Pro 300W · {}{}",
            if self.simulated() { "SIMULATED · " } else { "" },
            if self.is_cloud_mode() {
                "Cloud"
            } else {
                "Bluetooth"
            },
            if self.paths.instance_badge.is_empty() {
                ""
            } else {
                " · DEV"
            }
        );
        menu.set_dark(self.dark);
        menu.set_pal(pal_data);
        menu.set_health(health as i32);
        menu.set_status_title(title.into());
        menu.set_status_subtitle(subtitle.into());
        menu.set_flyout_open(self.flyout_open);
        menu.set_dashboard_open(self.dashboard_open);
        menu.set_connected(self.telemetry.conn_state == ConnState::Connected);
        menu.set_night_mode(self.settings.active_data.night_mode.clone().into());
        menu.set_clock_name(self.clock_mode_name().into());
    }

    /// Expose a clean CloudHealth snapshot for diagnostics/control commands.
    pub fn cloud_health(&self) -> Option<CloudHealth> {
        self.transport.as_backend().health()
    }
}

#[cfg(all(test, simulator))]
mod overview_text_tests {
    use super::*;
    use crate::buildinfo::BuildKind;
    use crate::sim::Scenario;

    fn simulated(tmp: &tempfile::TempDir, scenario: Scenario) -> AppController {
        let dir = |n: &str| tmp.path().join(n);
        let paths = RuntimePaths {
            build_kind: BuildKind::DevBuild,
            use_production: false,
            settings_dir: dir("settings"),
            local_dir: dir("local"),
            shared_lock_dir: dir("lock"),
            csv_default_dir: dir("csv"),
            provisioning_dir: dir("prov"),
            custom_settings_dir: true,
            instance_badge: String::new(),
            app_user_model_id: "X783Dashboard.App.Dev",
        };
        let mut ctrl = AppController::new(paths, Some(true));
        ctrl.start_simulation(scenario, 60.0).unwrap();
        ctrl
    }

    /// The palette colours the graph of all ports; a single port keeps its own colour, which the palette menu shows.
    #[test]
    fn palettes_colour_all_ports_and_a_single_port_keeps_its_own() {
        use crate::appearance::{GraphPalette::{Aurora, Jade, Spectrum, Sunset}, OverviewStyle};
        let tmp = tempfile::TempDir::new().unwrap();
        let mut c = simulated(&tmp, Scenario::MultiPort);
        // One custom colour; the others are the defaults of the Overview.
        c.appearance.port_colours[3] = "#ff8b51".into();
        for dark in [true, false] {
            c.dark = dark;
            for style in [OverviewStyle::Line, OverviewStyle::Pixel, OverviewStyle::Bars] {
                for port in std::iter::once(None).chain((0..PORT_COUNT).map(Some)) {
                    let mut seen: Vec<Vec<u8>> = Vec::new();
                    for tone in [Aurora, Jade, Sunset, Spectrum] {
                        c.appearance.graph_palette = tone;
                        let pal = c.overview_palette();
                        if let Some(p) = port {
                            assert_eq!(pal.port_ink(p), pal.ports[p], "the menu and the tiles show the colour of the graph");
                        }
                        let (samples, start, end, gaps) = c.chart_timeline();
                        let window = crate::power_viz::overview::Window { samples: &samples, start, end, gaps: &gaps };
                        let peak = window.stats(port).peak.unwrap_or(0.);
                        let timing = crate::power_viz::overview::Timing { fresh: true, stale: false, before: None, transport: None };
                        let chart = crate::power_viz::overview::render(&window, port, style, &pal, false, peak, (300., 100., 1.), timing);
                        let pixels = chart.image.to_rgba8().unwrap().as_bytes().to_vec();
                        if !seen.contains(&pixels) {
                            seen.push(pixels);
                        }
                    }
                    let expected = if port.is_none() { 4 } else { 1 };
                    assert_eq!(seen.len(), expected, "{style:?}, port {port:?}, dark {dark}");
                }
            }
        }
    }

    #[test]
    fn the_display_card_names_the_next_scheduled_change() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut ctrl = simulated(&tmp, Scenario::Overnight);
        let t0 = ctrl.now(); // 22:25
        let (_, next, note) = ctrl.display_schedule_texts();
        assert_eq!((next.as_str(), note.as_str()), ("Screen off · 22:30", ""));
        ctrl.advance_simulation_to(t0 + 8.0 * 60.0);
        let (summary, next, note) = ctrl.display_schedule_texts();
        assert_eq!(summary, "Screen off · readings pause");
        assert_eq!(next, "Day display · 06:30");
        assert_eq!(note, ctrl.monitoring.reason);
    }

    #[test]
    fn open_sessions_are_a_lower_bound_when_not_fully_observed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ctrl = AppController::new(simulated(&tmp, Scenario::Idle).paths.clone(), Some(true));
        assert_eq!(ctrl.open_sessions_text(), ("Open sessions".into(), "None".into()));
        let mut ctrl = simulated(&tmp, Scenario::Overnight);
        let t0 = ctrl.now();
        ctrl.advance_simulation_to(t0 + 60.0 * 60.0);
        let (label, value) = ctrl.open_sessions_text();
        assert!(label.starts_with("Open sessions · "), "{label}");
        assert!(value.starts_with("≥ "), "{value}");
    }
}
