//! Build classification and strict development vs. production isolation (`buildinfo.py`).
//!
//! Guarantees that `cargo run` and binaries under `rust/target/...` ALWAYS classify as
//! development (`DevBuild`) and default to isolated `dev` directories and `DEV_APP_USER_MODEL_ID`,
//! never touching the installed production Dashboard, production settings, DPAPI stores, or HKCU Run.

use std::path::{Path, PathBuf};

use x783_core::config::{APP_DIR_NAME, config_dir, dev_config_dir, set_development, shared_local_dir};

pub const APP_NAME: &str = "UGREEN X783 Dashboard";
pub const APP_VERSION: &str = "2.0.0-r5.6.15";
pub const SOURCE_DIGEST: &str = "rust-r5.6.15";
pub const PROD_APP_USER_MODEL_ID: &str = "X783Dashboard.App";
pub const DEV_APP_USER_MODEL_ID: &str = "X783Dashboard.App.Dev";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildKind {
    Installed,
    Portable,
    DevBuild,
    Source,
}

impl BuildKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Portable => "portable",
            Self::DevBuild => "dev-build",
            Self::Source => "source",
        }
    }

    pub const fn is_production(self) -> bool {
        matches!(self, Self::Installed | Self::Portable)
    }
}

/// Classify the running executable path using the same rules as Python `buildinfo.py`,
/// plus Cargo `target` / `Cargo.toml` workspace detection.
pub fn classify_exe(exe: &Path) -> BuildKind {
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let installed_dir = PathBuf::from(local_app)
            .join("Programs")
            .join(APP_DIR_NAME);
        if let Some(parent) = exe.parent()
            && paths_equal_ci(parent, &installed_dir)
        {
            return BuildKind::Installed;
        }
    }

    let mut cur = exe.parent();
    for _ in 0..16 {
        let Some(dir) = cur else { break };
        if dir.join("Cargo.toml").exists()
            || (dir.join("build_exe.ps1").exists() && dir.join("x783_dashboard").is_dir())
        {
            return BuildKind::DevBuild;
        }
        cur = dir.parent();
    }
    BuildKind::Portable
}

pub fn current_exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("x783-app.exe"))
}

pub fn current_build_kind() -> BuildKind {
    classify_exe(&current_exe_path())
}

pub fn is_production() -> bool {
    current_build_kind().is_production()
}

pub fn paths_equal_ci(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub build_kind: BuildKind,
    pub use_production: bool,
    pub settings_dir: PathBuf,
    pub local_dir: PathBuf,
    pub shared_lock_dir: PathBuf,
    pub csv_default_dir: PathBuf,
    pub provisioning_dir: PathBuf,
    pub custom_settings_dir: bool,
    pub instance_badge: String,
    pub app_user_model_id: &'static str,
}

impl RuntimePaths {
    /// `local_dir` is shared by every development profile. An instance with its own settings folder
    /// (named profile, --demo, --bench-live) keeps its logs there, out of the real ones.
    pub fn log_dir(&self) -> PathBuf {
        if self.custom_settings_dir { &self.settings_dir } else { &self.local_dir }.join("logs")
    }
}

/// Resolve all runtime directories and configure `x783_core::config` isolation flags.
pub fn resolve_runtime_paths(
    settings_dir_override: Option<&Path>,
    production_settings_flag: bool,
    autostart_flag: bool,
) -> RuntimePaths {
    let build_kind = current_build_kind();
    let use_production = build_kind.is_production() || production_settings_flag || autostart_flag;

    // Dev builds default strictly to dev isolation unless explicitly overridden.
    set_development(!use_production);

    let custom_settings_dir = settings_dir_override.is_some();
    let settings_dir = match settings_dir_override {
        Some(p) => p.to_path_buf(),
        None if use_production => config_dir(),
        None => dev_config_dir(),
    };

    let shared_lock_dir = shared_local_dir();
    let local_dir = if use_production {
        shared_lock_dir.clone()
    } else {
        shared_lock_dir.join("dev")
    };

    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let csv_default_dir = if use_production {
        home.join("Documents").join("UGREEN X783 Telemetry")
    } else {
        home.join("Documents")
            .join("UGREEN X783 Telemetry (development)")
    };

    let provisioning_dir = if use_production && !custom_settings_dir {
        shared_lock_dir.join("provisioning")
    } else {
        settings_dir.join("provisioning")
    };

    let mut badge = String::new();
    if let Some(ov) = settings_dir_override
        && !paths_equal_ci(ov, &config_dir())
    {
        let base = ov
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "custom".into());
        badge.push_str(&format!(" [settings: {base}]"));
    }
    if !build_kind.is_production() {
        badge.push_str(&format!(
            " [DEVELOPMENT {} {}]",
            build_kind.as_str(),
            APP_VERSION
        ));
    }

    let app_user_model_id = if build_kind.is_production() {
        PROD_APP_USER_MODEL_ID
    } else {
        DEV_APP_USER_MODEL_ID
    };

    RuntimePaths {
        build_kind,
        use_production,
        settings_dir,
        local_dir,
        shared_lock_dir,
        csv_default_dir,
        provisioning_dir,
        custom_settings_dir,
        instance_badge: badge,
        app_user_model_id,
    }
}

#[cfg(test)]
mod label_tests {
    use super::*;

    /// Both are raised by hand; a build must not name two versions.
    #[test]
    fn version_and_source_label_agree() {
        assert_eq!(APP_VERSION.strip_prefix("2.0.0-"), SOURCE_DIGEST.strip_prefix("rust-"));
    }
}
