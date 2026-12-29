//! Per-user Windows autostart (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`)
//! matching `desktop/x783_dashboard/autostart.py`.
//!
//! Safety invariants:
//! - Hard-refuses all registry writes when `X783_DASHBOARD_TESTING` is set.
//! - Development copies NEVER write or delete HKCU Run (inspect & report only).
//! - Startup sync (`explicit = false`) never silently overwrites another valid executable's entry.

use std::path::PathBuf;

use crate::buildinfo::{APP_NAME, current_exe_path, is_production, paths_equal_ci};

pub const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
pub const VALUE_NAME: &str = APP_NAME;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartOwner {
    None,
    ThisCopy(String),
    OtherCopy { command: String, target_exists: bool },
}

#[derive(Debug, Clone)]
pub struct AutostartSyncResult {
    pub changed: bool,
    /// Windows did not carry out what was asked for.
    pub failed: bool,
    pub message: String,
    pub owner: AutostartOwner,
}

fn testing_blocked() -> bool {
    std::env::var("X783_DASHBOARD_TESTING")
        .map(|v| !v.trim().is_empty() && v.trim() != "0")
        .unwrap_or(false)
}

fn parse_target_exe(cmd: &str) -> Option<PathBuf> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        Some(PathBuf::from(&rest[..end]))
    } else {
        trimmed.split_whitespace().next().map(PathBuf::from)
    }
}

pub fn command_for_current_exe() -> String {
    format!("\"{}\" --autostart", current_exe_path().display())
}

#[cfg(windows)]
fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
pub fn read_run_entry() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    unsafe {
        let subkey = wide_nul(RUN_SUBKEY);
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let vname = wide_nul(VALUE_NAME);
        let mut typ: u32 = 0;
        let mut len: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            vname.as_ptr(),
            std::ptr::null(),
            &mut typ,
            std::ptr::null_mut(),
            &mut len,
        );
        if rc != 0 || typ != REG_SZ || len == 0 {
            RegCloseKey(hkey);
            return None;
        }
        let mut buf: Vec<u16> = vec![0; (len as usize).div_ceil(2)];
        let rc2 = RegQueryValueExW(
            hkey,
            vname.as_ptr(),
            std::ptr::null(),
            &mut typ,
            buf.as_mut_ptr() as *mut u8,
            &mut len,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return None;
        }
        while buf.last() == Some(&0) {
            buf.pop();
        }
        Some(String::from_utf16_lossy(&buf))
    }
}

#[cfg(not(windows))]
pub fn read_run_entry() -> Option<String> {
    None
}

#[cfg(windows)]
fn write_run_entry(cmd: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegOpenKeyExW, RegSetValueExW,
    };

    unsafe {
        let subkey = wide_nul(RUN_SUBKEY);
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut hkey);
        if rc != 0 {
            return Err(format!("RegOpenKeyExW failed ({rc})"));
        }
        let vname = wide_nul(VALUE_NAME);
        let data = wide_nul(cmd);
        let rc2 = RegSetValueExW(
            hkey,
            vname.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            (data.len() * 2) as u32,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return Err(format!("RegSetValueExW failed ({rc2})"));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
fn write_run_entry(_cmd: &str) -> Result<(), String> {
    Err("Windows registry unavailable".into())
}

#[cfg(windows)]
fn delete_run_entry() -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
    };

    unsafe {
        let subkey = wide_nul(RUN_SUBKEY);
        let mut hkey: HKEY = std::ptr::null_mut();
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut hkey);
        if rc != 0 {
            return Err(format!("RegOpenKeyExW failed ({rc})"));
        }
        let vname = wide_nul(VALUE_NAME);
        let rc = RegDeleteValueW(hkey, vname.as_ptr());
        RegCloseKey(hkey);
        if rc == 0 { Ok(()) } else { Err(format!("RegDeleteValueW failed ({rc})")) }
    }
}

#[cfg(not(windows))]
fn delete_run_entry() -> Result<(), String> {
    Ok(())
}

pub fn inspect_owner() -> AutostartOwner {
    let Some(cmd) = read_run_entry() else {
        return AutostartOwner::None;
    };
    let this_exe = current_exe_path();
    if let Some(target) = parse_target_exe(&cmd) {
        if paths_equal_ci(&target, &this_exe) {
            return AutostartOwner::ThisCopy(cmd);
        }
        return AutostartOwner::OtherCopy {
            target_exists: target.exists(),
            command: cmd,
        };
    }
    AutostartOwner::OtherCopy {
        command: cmd,
        target_exists: false,
    }
}

/// Synchronize Windows autostart according to strict ownership & dev-isolation rules.
pub fn sync_autostart(enabled: bool, explicit: bool) -> AutostartSyncResult {
    let owner = inspect_owner();
    if testing_blocked() {
        return AutostartSyncResult {
            changed: false,
            failed: false,
            message: "blocked: X783_DASHBOARD_TESTING is set".into(),
            owner,
        };
    }
    if !is_production() {
        return AutostartSyncResult {
            changed: false,
            failed: false,
            message: "kept: development copies never change Windows autostart".into(),
            owner,
        };
    }

    if enabled {
        let can_write = match &owner {
            AutostartOwner::None | AutostartOwner::ThisCopy(_) => true,
            AutostartOwner::OtherCopy { target_exists, .. } => explicit || !*target_exists,
        };
        if !can_write {
            return AutostartSyncResult {
                changed: false,
                failed: false,
                message: "kept: another installed copy owns Windows autostart".into(),
                owner,
            };
        }
        let cmd = command_for_current_exe();
        let written = write_run_entry(&cmd);
        outcome(true, written, inspect_owner())
    } else {
        let can_delete = match &owner {
            AutostartOwner::None => false,
            AutostartOwner::ThisCopy(_) => true,
            AutostartOwner::OtherCopy { target_exists, .. } => !*target_exists,
        };
        if !can_delete {
            return AutostartSyncResult {
                changed: false,
                failed: false,
                message: "kept: autostart belongs to another copy".into(),
                owner,
            };
        }
        let removed = delete_run_entry();
        outcome(false, removed, inspect_owner())
    }
}

/// Judged by what is in the registry afterwards, not by the answer to the change.
fn outcome(enabled: bool, res: Result<(), String>, owner: AutostartOwner) -> AutostartSyncResult {
    let ok = enabled == matches!(owner, AutostartOwner::ThisCopy(_));
    let message = match (&res, ok) {
        (_, true) if enabled => "Windows autostart enabled for this copy".into(),
        (_, true) => "Windows autostart disabled".into(),
        (Err(e), false) => format!("failed to update Windows autostart: {e}"),
        (Ok(()), false) => "failed to update Windows autostart: the entry is unchanged".into(),
    };
    AutostartSyncResult { changed: ok, failed: !ok, message, owner }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_counts_only_when_the_registry_shows_it() {
        let mine = || AutostartOwner::ThisCopy(String::new());
        let denied = || Err("RegOpenKeyExW failed (5)".to_string());
        for (enabled, answer, owner, failed) in [
            (true, Ok(()), mine(), false),
            (true, denied(), AutostartOwner::None, true),
            (true, Ok(()), AutostartOwner::None, true),
            (false, Ok(()), AutostartOwner::None, false),
            (false, denied(), mine(), true),
            (false, Ok(()), mine(), true),
        ] {
            let r = outcome(enabled, answer.clone(), owner);
            assert_eq!(r.failed, failed, "{enabled} {answer:?}: {}", r.message);
        }
    }
}
