//! Offline switch: enforces whether this process may contact UGREEN servers at all.
//!
//! Offline (= Bluetooth mode) forbids every UGREEN network call. A thread-local RAII guard
//! (`temporary_cloud_access`) enables read-only account checks on a single worker thread
//! without ever flipping global offline mode for other threads (M1.1 race fix).

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

use thiserror::Error;

static CLOUD_ALLOWED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static THREAD_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("Offline (Bluetooth mode): {0} are not contacted")]
pub struct OfflineError(pub String);

pub fn set_cloud_allowed(allowed: bool) {
    CLOUD_ALLOWED.store(allowed, Ordering::SeqCst);
}

pub fn cloud_allowed() -> bool {
    THREAD_OVERRIDE.with(|cell| match cell.get() {
        Some(v) => v,
        None => CLOUD_ALLOWED.load(Ordering::SeqCst),
    })
}

pub fn check(what: &str) -> Result<(), OfflineError> {
    if !cloud_allowed() {
        return Err(OfflineError(what.to_string()));
    }
    Ok(())
}

/// RAII guard enabling UGREEN cloud access on the current thread only; restores previous state on drop.
pub struct TemporaryCloudGuard {
    prev: Option<bool>,
}

impl Drop for TemporaryCloudGuard {
    fn drop(&mut self) {
        THREAD_OVERRIDE.with(|cell| cell.set(self.prev));
    }
}

pub fn temporary_cloud_access() -> TemporaryCloudGuard {
    let prev = THREAD_OVERRIDE.with(|cell| {
        let old = cell.get();
        cell.set(Some(true));
        old
    });
    TemporaryCloudGuard { prev }
}
