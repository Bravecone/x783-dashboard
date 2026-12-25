//! Crash-safe, append-only SQLite provisioning journal (`journal.sqlite`).
//!
//! Byte-compatible schema, trigger names, generation hashing, and reconciliation kinds with
//! Python `onboarding/x783_onboarding/journal.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use rand::RngCore;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::OnboardingError;
use crate::payloads::canonical_mac;

pub const GENERATION_KIND: &str = "x783-generation-v1";

pub const RECOVERY_OFFICIAL_APP: &str = "recovered_via_official_app";
pub const RECOVERY_VERIFIED_ABSENT: &str = "verified_absent_after_reset";
pub const RECOVERY_KINDS: &[&str] = &[RECOVERY_OFFICIAL_APP, RECOVERY_VERIFIED_ABSENT];

pub const COMPLETION_KIND: &str = "verified_complete_after_run";
pub const IN_RUN_COMPLETION_KIND: &str = "verified_complete_in_run";
pub const LICENCE_COMPLETION_KIND: &str = "verified_complete_after_uncertain_licence";
pub const COMPLETION_KINDS: &[&str] = &[
    COMPLETION_KIND,
    IN_RUN_COMPLETION_KIND,
    LICENCE_COMPLETION_KIND,
];
pub const RECONCILIATION_KINDS: &[&str] = &[
    RECOVERY_OFFICIAL_APP,
    RECOVERY_VERIFIED_ABSENT,
    COMPLETION_KIND,
    IN_RUN_COMPLETION_KIND,
    LICENCE_COMPLETION_KIND,
];
pub const COMPLETE_PHASES: [&str; 4] = ["BLUETOOTH", "BLE_WIFI", "WIFI", "BLE_LICENSE"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindEntry {
    pub phase: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Generation {
    pub base: String,
    pub number: i64,
    pub workflow: String,
    pub opened_at: Option<f64>,
    pub target_fingerprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReconciliationRecord {
    pub id: i64,
    pub kind: String,
    pub recorded_at: f64,
}

/// Compute the deterministic base workflow ID matching Python `account.workflow_id_for`.
pub fn workflow_id_for(
    account_id: &str,
    region: &str,
    serial: &str,
    mac: &str,
) -> Result<String, OnboardingError> {
    let canon = canonical_mac(mac)?;
    let arr = serde_json::json!([account_id, region, serial, canon]);
    let raw = serde_json::to_vec(&arr)
        .map_err(|_| OnboardingError::state("invalid_workflow_inputs"))?;
    Ok(hex::encode(Sha256::digest(&raw)))
}

/// Compute the workflow ID for a numbered attempt generation (>0).
pub fn generation_workflow_id(base: &str, number: i64) -> String {
    let arr = serde_json::json!([GENERATION_KIND, base, number]);
    let raw = serde_json::to_vec(&arr).unwrap_or_default();
    hex::encode(Sha256::digest(&raw))
}

/// Check if phase status map represents all 4 writes accepted.
pub fn entries_all_accepted(entries: &BTreeMap<String, String>) -> bool {
    entries.len() == COMPLETE_PHASES.len()
        && COMPLETE_PHASES
            .iter()
            .all(|p| entries.get(*p).map(String::as_str) == Some("accepted"))
}

/// Check if phase status map is Cloud-verifiable (all accepted, or only `BLE_LICENSE` uncertain).
pub fn entries_cloud_verifiable(entries: &BTreeMap<String, String>) -> bool {
    entries.len() == COMPLETE_PHASES.len()
        && COMPLETE_PHASES.iter().all(|p| {
            let Some(v) = entries.get(*p).map(String::as_str) else {
                return false;
            };
            if *p == "BLE_LICENSE" {
                matches!(v, "accepted" | "uncertain")
            } else {
                v == "accepted"
            }
        })
}

pub struct BindJournal {
    pub durable: bool,
    pub path: Option<PathBuf>,
    db: Connection,
}

impl BindJournal {
    pub fn open_memory() -> Result<Self, OnboardingError> {
        let db = Connection::open_in_memory()
            .map_err(|_| OnboardingError::state("journal_open_failed"))?;
        Self::init(db, false, None)
    }

    pub fn open(path: &Path) -> Result<Self, OnboardingError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|_| OnboardingError::state("journal_open_failed"))?;
        }
        let db =
            Connection::open(path).map_err(|_| OnboardingError::state("journal_open_failed"))?;
        let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        Self::init(db, true, Some(resolved))
    }

    fn init(db: Connection, durable: bool, path: Option<PathBuf>) -> Result<Self, OnboardingError> {
        db.execute_batch(
            "PRAGMA synchronous=FULL;
             CREATE TABLE IF NOT EXISTS bind_attempt (
                 workflow TEXT NOT NULL,
                 phase TEXT NOT NULL,
                 digest TEXT NOT NULL,
                 status TEXT NOT NULL,
                 PRIMARY KEY(workflow, phase)
             );",
        )
        .map_err(|_| OnboardingError::state("journal_init_failed"))?;
        Ok(Self { durable, path, db })
    }

    fn guard(&self, table: &str, allow_resolve: bool) -> Result<(), OnboardingError> {
        let no_delete = format!(
            "CREATE TRIGGER IF NOT EXISTS {table}_no_delete BEFORE DELETE ON {table} \
             BEGIN SELECT RAISE(ABORT, 'journal_append_only'); END;"
        );
        let when = if allow_resolve {
            "WHEN OLD.status != 'uncertain' OR NEW.status NOT IN ('accepted','rejected') \
             OR NEW.workflow != OLD.workflow OR NEW.phase != OLD.phase OR NEW.digest != OLD.digest "
        } else {
            ""
        };
        let no_update = format!(
            "CREATE TRIGGER IF NOT EXISTS {table}_no_update BEFORE UPDATE ON {table} {when}\
             BEGIN SELECT RAISE(ABORT, 'journal_append_only'); END;"
        );
        self.db
            .execute_batch(&format!("{no_delete}\n{no_update}"))
            .map_err(|_| OnboardingError::state("journal_guard_failed"))
    }

    fn has_table(&self, table: &str) -> bool {
        self.db
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
                params![table],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Commit `'uncertain'` BEFORE any persistent BLE or Cloud write is transmitted.
    pub fn reserve(
        &self,
        workflow: &str,
        phase: &str,
        request_bytes: &[u8],
    ) -> Result<(), OnboardingError> {
        self.guard("bind_attempt", true)?;
        let digest = hex::encode(Sha256::digest(request_bytes));
        match self.db.execute(
            "INSERT INTO bind_attempt VALUES (?1, ?2, ?3, 'uncertain')",
            params![workflow, phase, digest],
        ) {
            Ok(_) => Ok(()),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(OnboardingError::reconciliation_required(
                    "bind_already_attempted",
                ))
            }
            Err(_) => Err(OnboardingError::reconciliation_required(
                "bind_already_attempted",
            )),
        }
    }

    /// Resolve `'uncertain'` -> `'accepted'` or `'rejected'` once.
    pub fn record(&self, workflow: &str, phase: &str, status: &str) -> Result<(), OnboardingError> {
        if !matches!(status, "accepted" | "rejected") {
            return Err(OnboardingError::state("invalid_journal_status"));
        }
        let changed = self
            .db
            .execute(
                "UPDATE bind_attempt SET status=?1 WHERE workflow=?2 AND phase=?3 AND status='uncertain'",
                params![status, workflow, phase],
            )
            .map_err(|_| OnboardingError::reconciliation_required("invalid_journal_transition"))?;
        if changed != 1 {
            return Err(OnboardingError::reconciliation_required(
                "invalid_journal_transition",
            ));
        }
        Ok(())
    }

    /// Random identity of this journal file, created lazily on first request only.
    pub fn instance_id(&self) -> Result<String, OnboardingError> {
        if !self.durable {
            return Err(OnboardingError::state("durable_journal_required"));
        }
        self.db
            .execute(
                "CREATE TABLE IF NOT EXISTS journal_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
                [],
            )
            .map_err(|_| OnboardingError::state("journal_meta_failed"))?;
        let mut rnd = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut rnd);
        let id = hex::encode(rnd);
        self.db
            .execute(
                "INSERT OR IGNORE INTO journal_meta VALUES ('instance_id', ?1)",
                params![id],
            )
            .map_err(|_| OnboardingError::state("journal_meta_failed"))?;
        self.db
            .query_row(
                "SELECT value FROM journal_meta WHERE key='instance_id'",
                [],
                |r| r.get(0),
            )
            .map_err(|_| OnboardingError::state("journal_meta_failed"))
    }

    /// Durable single-use authorization consumption, committed BEFORE any persistent write.
    pub fn consume_authorization(
        &self,
        nonce: &str,
        authorization_sha256: &str,
        workflow: &str,
        consumed_at: f64,
    ) -> Result<(), OnboardingError> {
        self.db
            .execute(
                "CREATE TABLE IF NOT EXISTS authorization_use (\
                    nonce TEXT PRIMARY KEY, \
                    authorization_sha256 TEXT NOT NULL, \
                    workflow TEXT NOT NULL, \
                    consumed_at REAL NOT NULL)",
                [],
            )
            .map_err(|_| OnboardingError::state("journal_auth_table_failed"))?;
        self.guard("authorization_use", false)?;
        match self.db.execute(
            "INSERT INTO authorization_use VALUES (?1, ?2, ?3, ?4)",
            params![nonce, authorization_sha256, workflow, consumed_at],
        ) {
            Ok(_) => Ok(()),
            Err(_) => Err(OnboardingError::reconciliation_required(
                "authorization_already_consumed",
            )),
        }
    }

    pub fn add_reconciliation(
        &self,
        workflow: &str,
        kind: &str,
        recorded_at: f64,
    ) -> Result<i64, OnboardingError> {
        if !RECONCILIATION_KINDS.contains(&kind) {
            return Err(OnboardingError::state("unsupported_reconciliation_kind"));
        }
        if self.entries(workflow).is_empty() {
            return Err(OnboardingError::state("no_transaction_to_reconcile"));
        }
        if kind == LICENCE_COMPLETION_KIND {
            if !self.cloud_verifiable(workflow) || self.all_accepted(workflow) {
                return Err(OnboardingError::state(
                    "completion_requires_every_write_accepted",
                ));
            }
        } else if COMPLETION_KINDS.contains(&kind) && !self.all_accepted(workflow) {
            return Err(OnboardingError::state(
                "completion_requires_every_write_accepted",
            ));
        }
        self.db
            .execute(
                "CREATE TABLE IF NOT EXISTS reconciliation (\
                    id INTEGER PRIMARY KEY AUTOINCREMENT, \
                    workflow TEXT NOT NULL, \
                    kind TEXT NOT NULL, \
                    recorded_at REAL NOT NULL)",
                [],
            )
            .map_err(|_| OnboardingError::state("journal_reconcile_failed"))?;
        self.guard("reconciliation", false)?;
        self.db
            .execute(
                "INSERT INTO reconciliation (workflow, kind, recorded_at) VALUES (?1, ?2, ?3)",
                params![workflow, kind, recorded_at],
            )
            .map_err(|_| OnboardingError::state("journal_reconcile_failed"))?;
        Ok(self.db.last_insert_rowid())
    }

    pub fn entries(&self, workflow: &str) -> Vec<BindEntry> {
        let mut stmt = match self
            .db
            .prepare("SELECT phase, status FROM bind_attempt WHERE workflow=?1 ORDER BY phase")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![workflow], |r| {
            Ok(BindEntry {
                phase: r.get(0)?,
                status: r.get(1)?,
            })
        })
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
    }

    pub fn entries_map(&self, workflow: &str) -> BTreeMap<String, String> {
        self.entries(workflow)
            .into_iter()
            .map(|e| (e.phase, e.status))
            .collect()
    }

    pub fn all_accepted(&self, workflow: &str) -> bool {
        entries_all_accepted(&self.entries_map(workflow))
    }

    pub fn cloud_verifiable(&self, workflow: &str) -> bool {
        entries_cloud_verifiable(&self.entries_map(workflow))
    }

    pub fn reconciliation_records(&self, workflow: &str) -> Vec<ReconciliationRecord> {
        if !self.has_table("reconciliation") {
            return Vec::new();
        }
        let mut stmt = match self.db.prepare(
            "SELECT id, kind, recorded_at FROM reconciliation WHERE workflow=?1 ORDER BY id",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![workflow], |r| {
            Ok(ReconciliationRecord {
                id: r.get(0)?,
                kind: r.get(1)?,
                recorded_at: r.get(2)?,
            })
        })
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
    }

    pub fn reconciliations(&self, workflow: &str) -> Vec<String> {
        self.reconciliation_records(workflow)
            .into_iter()
            .map(|r| r.kind)
            .collect()
    }

    pub fn completed(&self, workflow: &str) -> bool {
        self.reconciliations(workflow)
            .iter()
            .any(|k| COMPLETION_KINDS.contains(&k.as_str()))
    }

    pub fn unconfirmed(&self) -> Vec<String> {
        if !self.has_table("bind_attempt") {
            return Vec::new();
        }
        let mut stmt = match self
            .db
            .prepare("SELECT DISTINCT workflow FROM bind_attempt ORDER BY workflow")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let workflows: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .ok()
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default();
        workflows
            .into_iter()
            .filter(|w| self.cloud_verifiable(w) && !self.completed(w))
            .collect()
    }

    fn generation_rows_by(&self, column: &str, val: &str) -> Vec<(Generation, String)> {
        if !self.has_table("generation") {
            return Vec::new();
        }
        let sql = format!(
            "SELECT base, generation, workflow, opened_at, target_fingerprint, retired_evidence \
             FROM generation WHERE {column}=?1 ORDER BY generation"
        );
        let mut stmt = match self.db.prepare(&sql) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![val], |r| {
            Ok((
                Generation {
                    base: r.get(0)?,
                    number: r.get(1)?,
                    workflow: r.get(2)?,
                    opened_at: Some(r.get(3)?),
                    target_fingerprint: Some(r.get(4)?),
                },
                r.get::<_, String>(5)?,
            ))
        })
        .ok()
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
    }

    pub fn active_generation(&self, base: &str) -> Generation {
        let rows = self.generation_rows_by("base", base);
        rows.into_iter().last().map(|(g, _)| g).unwrap_or(Generation {
            base: base.to_string(),
            number: 0,
            workflow: base.to_string(),
            opened_at: None,
            target_fingerprint: None,
        })
    }

    pub fn generation_of(&self, workflow: &str) -> Generation {
        let rows = self.generation_rows_by("workflow", workflow);
        rows.into_iter()
            .next()
            .map(|(g, _)| g)
            .unwrap_or(Generation {
                base: workflow.to_string(),
                number: 0,
                workflow: workflow.to_string(),
                opened_at: None,
                target_fingerprint: None,
            })
    }

    pub fn retired_evidence(&self, target_fingerprint: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for (_, retired_json) in self.generation_rows_by("target_fingerprint", target_fingerprint) {
            if let Ok(list) = serde_json::from_str::<Vec<String>>(&retired_json) {
                out.extend(list);
            }
        }
        out
    }

    pub fn last_consumed_at(&self, workflow: &str) -> Option<f64> {
        if !self.has_table("authorization_use") {
            return None;
        }
        self.db
            .query_row(
                "SELECT MAX(consumed_at) FROM authorization_use WHERE workflow=?1",
                params![workflow],
                |r| r.get::<_, Option<f64>>(0),
            )
            .ok()
            .flatten()
    }

    pub fn authorization_uses(&self) -> Vec<(String, String)> {
        if !self.has_table("authorization_use") {
            return Vec::new();
        }
        let mut stmt = match self.db.prepare(
            "SELECT authorization_sha256, workflow FROM authorization_use ORDER BY consumed_at",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok()
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
    }

    pub fn open_generation(
        &self,
        predecessor: &str,
        target_fingerprint: &str,
        retired_evidence: &[String],
        opened_at: f64,
    ) -> Result<Generation, OnboardingError> {
        let current = self.generation_of(predecessor);
        if self.active_generation(&current.base).workflow != predecessor {
            return Err(OnboardingError::state("generation_not_latest"));
        }
        if self.entries(predecessor).is_empty() {
            return Err(OnboardingError::state("generation_unused"));
        }
        let consumed = self
            .last_consumed_at(predecessor)
            .ok_or_else(|| OnboardingError::state("generation_without_authorization"))?;
        let recovered: Vec<ReconciliationRecord> = self
            .reconciliation_records(predecessor)
            .into_iter()
            .filter(|r| RECOVERY_KINDS.contains(&r.kind.as_str()) && r.recorded_at > consumed)
            .collect();
        let last_rec = recovered
            .last()
            .ok_or_else(|| OnboardingError::state("recovery_not_recorded"))?;
        if current.number != 0
            && current.target_fingerprint.as_deref() != Some(target_fingerprint)
        {
            return Err(OnboardingError::state("generation_target_mismatch"));
        }
        let mut retired: Vec<String> = retired_evidence
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if retired.is_empty()
            || !retired
                .iter()
                .all(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(OnboardingError::state("generation_evidence_required"));
        }
        retired.sort();
        if opened_at <= last_rec.recorded_at {
            return Err(OnboardingError::state("generation_clock_mismatch"));
        }
        let number = current.number + 1;
        let workflow = generation_workflow_id(&current.base, number);
        let retired_json = serde_json::to_string(&retired)
            .map_err(|_| OnboardingError::state("generation_evidence_required"))?;

        self.db
            .execute(
                "CREATE TABLE IF NOT EXISTS generation (\
                    base TEXT NOT NULL, \
                    generation INTEGER NOT NULL, \
                    workflow TEXT NOT NULL UNIQUE, \
                    predecessor TEXT NOT NULL UNIQUE, \
                    target_fingerprint TEXT NOT NULL, \
                    reconciliation_id INTEGER NOT NULL, \
                    retired_evidence TEXT NOT NULL, \
                    opened_at REAL NOT NULL, \
                    PRIMARY KEY(base, generation))",
                [],
            )
            .map_err(|_| OnboardingError::state("generation_already_opened"))?;
        for table in ["generation", "reconciliation", "authorization_use"] {
            self.guard(table, false)?;
        }
        self.db
            .execute(
                "INSERT INTO generation VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    current.base,
                    number,
                    workflow,
                    predecessor,
                    target_fingerprint,
                    last_rec.id,
                    retired_json,
                    opened_at
                ],
            )
            .map_err(|_| OnboardingError::state("generation_already_opened"))?;
        Ok(Generation {
            base: current.base,
            number,
            workflow,
            opened_at: Some(opened_at),
            target_fingerprint: Some(target_fingerprint.to_string()),
        })
    }

}
