//! UI-agnostic device management coordinator: journal recovery, removal history, reset recovery,
//! and RAII pairing lease (`desktop/x783_dashboard/app_core/device_management.py`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::journal::{
    DeviceOperation, ManagementError, ManagementJournal, TRANSMITTED_STATES, Target,
    pending_setup_leases, reset_records,
};
use crate::transport::ConnState;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub reset_hold: bool,
    pub status_message: String,
    pub management_held: bool,
    pub hold_cloud_generations: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetOutcomeResult {
    pub reset_hold: bool,
    pub should_reconnect: bool,
}

/// RAII guard for a pairing lease in `operations.sqlite` (releases on drop).
pub struct PairingLeaseGuard {
    journal: ManagementJournal,
    pub operation_id: String,
    released: bool,
}

impl PairingLeaseGuard {
    pub fn release(mut self) -> Result<(), ManagementError> {
        self.released = true;
        self.journal.finish_pairing_lease(&self.operation_id, None)
    }
}

impl Drop for PairingLeaseGuard {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.journal.finish_pairing_lease(&self.operation_id, None);
        }
    }
}

/// Interface for Cloud startup recovery actions against the active Cloud engine (implemented in R2).
pub trait CloudRecoveryHook {
    fn clear_removed_association(&mut self, target: &Target) -> bool;
    fn management_snapshot(&self) -> Option<(String, u64)>; // (account_key, generation)
    fn begin_management(&mut self, target: &Target, generation: u64);
    fn end_management(&mut self);
    fn force_management_active(&mut self);
}

#[derive(Debug, Clone)]
pub struct DeviceManagementCoordinator {
    pub settings_dir: PathBuf,
    pub reset_hold: bool,
}

impl DeviceManagementCoordinator {
    pub fn new(settings_dir: impl Into<PathBuf>) -> Self {
        Self {
            settings_dir: settings_dir.into(),
            reset_hold: false,
        }
    }

    pub fn operations_db_path(&self) -> PathBuf {
        self.settings_dir.join("management").join("operations.sqlite")
    }

    pub fn last_confirmed_removal(&self, address: &str) -> Option<f64> {
        if address.is_empty() || !self.operations_db_path().exists() {
            return None;
        }
        ManagementJournal::open(&self.settings_dir)
            .ok()?
            .last_confirmed_removal(address)
            .ok()
            .flatten()
    }

    pub fn read_reset_records(&self) -> Vec<DeviceOperation> {
        reset_records(&self.settings_dir).unwrap_or_default()
    }

    pub fn pending_setup_leases(&self) -> Vec<String> {
        pending_setup_leases(&self.settings_dir).unwrap_or_default()
    }

    /// Local startup recovery before auto-connect (no network, login, or UGREEN mutation).
    pub fn recover_startup(
        &mut self,
        active_address: &str,
        mut cloud: Option<&mut dyn CloudRecoveryHook>,
        management_busy: bool,
    ) -> RecoveryReport {
        if !self.operations_db_path().exists() {
            return RecoveryReport {
                reset_hold: self.reset_hold,
                ..Default::default()
            };
        }
        let Ok(journal) = ManagementJournal::open(&self.settings_dir) else {
            if let Some(c) = cloud.as_deref_mut() {
                c.force_management_active();
            }
            return RecoveryReport {
                reset_hold: self.reset_hold,
                status_message: "The management record could not be read. Cloud monitoring is held; keep the management journal for recovery.".into(),
                management_held: true,
                hold_cloud_generations: Vec::new(),
            };
        };

        let mut held_gens = Vec::new();
        if let Some(c) = cloud.as_deref_mut() {
            if let Ok(awaiting) = journal.awaiting_cleanup() {
                for op in awaiting {
                    if c.clear_removed_association(&op.target) {
                        let _ = journal.mark_cleanup_applied(&op.operation_id, None);
                    }
                }
            }
            let pending = journal
                .pending()
                .or_else(|_| journal.all_non_terminal_without_interlock())
                .unwrap_or_default();
            if let Some((snap_account, snap_gen)) = c.management_snapshot() {
                for op in pending {
                    if TRANSMITTED_STATES.contains(&op.state.as_str())
                        && op.target.account_key == snap_account
                    {
                        c.begin_management(&op.target, snap_gen);
                        held_gens.push(snap_gen);
                    }
                }
            }
        }

        if !management_busy {
            let records = self.read_reset_records();
            if records
                .iter()
                .any(|op| op.outstanding() && op.target.address == active_address)
            {
                self.reset_hold = true;
                if let Some(c) = cloud {
                    c.force_management_active();
                }
            }
        }

        let waiting = match (journal.pending(), journal.awaiting_cleanup()) {
            (Ok(p), Ok(a)) => !p.is_empty() || !a.is_empty(),
            _ => true,
        };
        let msg = if waiting {
            "A charger management operation needs checking in Settings → Connection & account → Manage devices. Nothing will be repeated.".into()
        } else {
            String::new()
        };
        RecoveryReport {
            reset_hold: self.reset_hold,
            status_message: msg,
            management_held: waiting,
            hold_cloud_generations: held_gens,
        }
    }

    pub fn handle_reset_outcome(
        &mut self,
        op: &DeviceOperation,
        active_address: &str,
        conn_state: ConnState,
        cloud: Option<&mut dyn CloudRecoveryHook>,
    ) -> ResetOutcomeResult {
        if op.target.address != active_address {
            return ResetOutcomeResult {
                reset_hold: self.reset_hold,
                should_reconnect: false,
            };
        }
        if op.outstanding() {
            self.reset_hold = true;
            return ResetOutcomeResult {
                reset_hold: true,
                should_reconnect: false,
            };
        }
        self.reset_hold = false;
        if let Some(c) = cloud {
            c.end_management();
        }
        let should_reconnect = matches!(op.command.as_str(), "not_transmitted" | "rejected")
            && conn_state == ConnState::Disconnected;
        ResetOutcomeResult {
            reset_hold: false,
            should_reconnect,
        }
    }

    pub fn acquire_pairing_lease(&self) -> Result<PairingLeaseGuard, ManagementError> {
        let journal = ManagementJournal::open_with_reset_tables(&self.settings_dir)?;
        let op_id = journal.start_pairing_lease(None)?;
        Ok(PairingLeaseGuard {
            journal,
            operation_id: op_id,
            released: false,
        })
    }

    pub fn settings_dir(&self) -> &Path {
        &self.settings_dir
    }
}
