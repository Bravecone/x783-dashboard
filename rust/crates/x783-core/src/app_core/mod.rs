//! UI-agnostic application-core coordinators and presenters (native Rust port of `app_core/`).
//!
//! Zero GUI, network, or Bluetooth I/O dependencies.

pub mod connection;
pub mod device_management;
pub mod display;
pub mod presenters;
pub mod telemetry;
pub mod wake_control;

pub use connection::{
    CHARGER_OFFLINE, CLOUD_UNREACHABLE, ConnectionCoordinator, NOT_LINKED, PC_OFFLINE,
    SwitchOutcome,
};
pub use device_management::{
    DeviceManagementCoordinator, PairingLeaseGuard, RecoveryReport, ResetOutcomeResult,
};
pub use display::{
    ChangeStage, Control, DisplayCoordinator, DisplayEffect, DisplayEvent, DisplayEventKind, DisplayEvidence,
    DisplaySnapshot, DisplayTickContext, ManualChange, MonitoringStatus, Upcoming,
};
pub use presenters::{
    AppearancePresenter, CandidateAction, GalleryPlan, PAIRING_PAGES, PAIRING_STAGES,
    PAIRING_STEPS, PairingPresenter, StepState, UploadPresenter, X783_BUILTIN_IDS,
};
pub use telemetry::{
    RESUME_DEBOUNCE_S, RESUME_GAP_S, TelemetrySnapshot, TelemetryStore, WatchdogAlert,
};
pub use wake_control::{WAKE_PAUSE_S, WakeCommandEffect, WakeControlHandler};
