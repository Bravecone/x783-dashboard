//! Stage-scoped, single-use exact-payload write authorization (`WriteScope`).
//!
//! Permits strictly `BIND_1 -> SET07 -> BIND_2 -> SET08` (no `SET0D` for X783) for one target,
//! once, within `RUN_DEADLINE` (900 s), after durably consuming a random nonce in `BindJournal`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rand::RngCore;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::compatibility::ct_eq_hex;
use crate::discovery::{TargetPin, X783_PRODUCT};
use crate::error::OnboardingError;
use crate::framing::SET;
use crate::journal::BindJournal;
use crate::payloads::{WifiCredentials, canonical_mac, license_payload, wifi_payload};

pub const RUN_DEADLINE_S: f64 = 900.0;
pub const STEPS: [&str; 4] = ["BIND_1", "SET07", "BIND_2", "SET08"];

const ALLOWED_AUDIT_FIELDS: &[&str] = &[
    "authorization_sha256",
    "nonce_sha256",
    "target_fingerprint",
    "expires_at",
    "step",
    "reason",
];

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Append a secret-free audit line to `setup-audit.jsonl` (fsynced).
pub fn append_audit(
    path: &Path,
    event: &str,
    fields: &[(&str, Value)],
    at: f64,
) -> Result<(), OnboardingError> {
    for (k, v) in fields {
        if !ALLOWED_AUDIT_FIELDS.contains(k) {
            return Err(OnboardingError::state("unsafe_authorization_audit"));
        }
        if !(v.is_string() || v.is_i64() || v.is_u64() || v.is_f64()) {
            return Err(OnboardingError::state("unsafe_authorization_audit"));
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|_| OnboardingError::state("authorization_audit_write_failed"))?;
    }
    let mut obj = BTreeMap::new();
    obj.insert("at".to_string(), Value::from(at));
    obj.insert("event".to_string(), Value::from(event));
    for (k, v) in fields {
        obj.insert((*k).to_string(), v.clone());
    }
    let line = serde_json::to_string(&obj)
        .map_err(|_| OnboardingError::state("authorization_audit_write_failed"))?;
    let mut fh = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|_| OnboardingError::state("authorization_audit_write_failed"))?;
    writeln!(fh, "{line}")
        .and_then(|()| fh.flush())
        .and_then(|()| fh.sync_all())
        .map_err(|_| OnboardingError::state("authorization_audit_write_failed"))
}

pub struct WriteScope {
    pub digest: String,
    pub serial: String,
    pub mac: String,
    wifi: WifiCredentials,
    signaling_domain: String,
    audit_path: PathBuf,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    deadline: f64,
    index: usize,
    approved: Option<(&'static str, String)>,
    pending_bind: Option<&'static str>,
    host: Option<String>,
    ota: Option<String>,
    license: Option<(String, String, String)>,
    pub closed: bool,
    pub failed_reason: Option<&'static str>,
}

impl fmt::Debug for WriteScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<WriteScope redacted>")
    }
}

impl WriteScope {
    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn mark_failed(&mut self, reason: &'static str) {
        if !self.closed {
            self.closed = true;
            self.failed_reason = Some(reason);
            let _ = append_audit(
                &self.audit_path,
                "write_scope_closed",
                &[
                    ("authorization_sha256", Value::from(self.digest.clone())),
                    ("reason", Value::from(reason)),
                ],
                self.now(),
            );
        }
    }

    fn fail(&mut self, reason: &'static str) -> OnboardingError {
        self.mark_failed(reason);
        OnboardingError::state(reason)
    }

    pub fn ensure_open(&mut self) -> Result<(), OnboardingError> {
        if self.closed {
            return Err(OnboardingError::state("write_scope_closed"));
        }
        if self.now() > self.deadline {
            return Err(self.fail("write_scope_expired"));
        }
        Ok(())
    }

    fn require_step(&mut self, step: &'static str) -> Result<(), OnboardingError> {
        self.ensure_open()?;
        if self.index >= STEPS.len() || STEPS[self.index] != step {
            return Err(self.fail("write_operation_out_of_order"));
        }
        Ok(())
    }

    fn advance(&mut self, step: &'static str) -> Result<(), OnboardingError> {
        self.index += 1;
        append_audit(
            &self.audit_path,
            "write_permitted",
            &[
                ("authorization_sha256", Value::from(self.digest.clone())),
                ("step", Value::from(step)),
            ],
            self.now(),
        )
    }

    pub fn close(&mut self) -> Result<(), OnboardingError> {
        if !self.closed {
            self.closed = true;
            let step = if self.index > 0 {
                STEPS[self.index - 1]
            } else {
                "none"
            };
            append_audit(
                &self.audit_path,
                "write_scope_finished",
                &[
                    ("authorization_sha256", Value::from(self.digest.clone())),
                    ("step", Value::from(step)),
                ],
                self.now(),
            )?;
        }
        Ok(())
    }

    pub fn completed_steps(&self) -> &[&'static str] {
        &STEPS[..self.index]
    }

    fn expected_ble_payload(&mut self, step: &'static str) -> Result<Vec<u8>, OnboardingError> {
        match step {
            "SET07" => {
                let (Some(host), Some(ota)) = (&self.host, &self.ota) else {
                    return Err(self.fail("write_operation_out_of_order"));
                };
                wifi_payload(&self.wifi, &self.signaling_domain, host, ota)
            }
            "SET08" => {
                let Some((enc, pk, nonce)) = &self.license else {
                    return Err(self.fail("write_operation_out_of_order"));
                };
                license_payload(enc, pk, nonce)
            }
            _ => Err(self.fail("write_command_not_authorized")),
        }
    }

    /// Plaintext approval boundary in `SecureChannel`: re-derives exact payload and hashes wire bytes.
    pub fn approve_ble(
        &mut self,
        sof: u8,
        cmd: u8,
        plaintext: &[u8],
        wire: &[u8],
    ) -> Result<(), OnboardingError> {
        if sof != SET {
            return Err(self.fail("write_command_not_authorized"));
        }
        let step = match cmd {
            7 => "SET07",
            8 => "SET08",
            _ => return Err(self.fail("write_command_not_authorized")),
        };
        self.require_step(step)?;
        if self.approved.is_some() {
            return Err(self.fail("write_approval_already_pending"));
        }
        let expected = self.expected_ble_payload(step)?;
        if plaintext.len() != expected.len() || !bool::from(plaintext.ct_eq(&expected)) {
            return Err(self.fail("write_payload_not_authorized"));
        }
        self.approved = Some((step, sha256_hex(wire)));
        Ok(())
    }

    /// Wire transmission boundary in GATT backend: verifies complete frame matches approved hash.
    pub fn transmit_ble(&mut self, wire: &[u8]) -> Result<(), OnboardingError> {
        self.ensure_open()?;
        let Some((step, expected_hash)) = self.approved.take() else {
            return Err(self.fail("write_frame_not_approved"));
        };
        if !ct_eq_hex(&expected_hash, &sha256_hex(wire)) {
            return Err(self.fail("write_frame_not_approved"));
        }
        self.require_step(step)?;
        self.advance(step)
    }

    /// HTTP transmission boundary: checks exact bind request JSON fields and identity.
    pub fn consume_bind(&mut self, body: &Map<String, Value>) -> Result<(), OnboardingError> {
        let extra = body.get("extra").and_then(Value::as_object);
        let phase = extra
            .and_then(|e| e.get("connectType"))
            .and_then(|v| {
                if v.is_i64() || v.is_u64() {
                    v.as_i64()
                } else {
                    None
                }
            });
        let step = match phase {
            Some(1) => "BIND_1",
            Some(2) => "BIND_2",
            _ => return Err(self.fail("bind_request_not_authorized")),
        };
        self.require_step(step)?;
        if self.pending_bind.is_some() {
            return Err(self.fail("bind_already_pending"));
        }
        let expected_keys = [
            "productSerialNo",
            "deviceUniqueCode",
            "deviceType",
            "deviceName",
            "deviceMac",
            "extra",
        ];
        let body_keys_ok =
            body.len() == expected_keys.len() && expected_keys.iter().all(|k| body.contains_key(*k));
        let mac_ok = body
            .get("deviceMac")
            .and_then(Value::as_str)
            .and_then(|m| canonical_mac(m).ok())
            .is_some_and(|m| m == self.mac);
        let mut ok = body_keys_ok
            && body.get("productSerialNo").and_then(Value::as_str) == Some("030002")
            && body.get("deviceType").and_then(Value::as_str) == Some("smart_charger")
            && body.get("deviceUniqueCode").and_then(Value::as_str) == Some(self.serial.as_str())
            && mac_ok;

        if ok && let Some(ex) = extra {
            if phase == Some(1) {
                ok = ex.len() == 1 && ex.get("connectType").and_then(Value::as_i64) == Some(1);
            } else {
                let wifi_keys = [
                    "connectType",
                    "nonce",
                    "sn",
                    "version",
                    "mac",
                    "timestamp",
                    "sign",
                ];
                let ex_mac_ok = ex
                    .get("mac")
                    .and_then(Value::as_str)
                    .and_then(|m| canonical_mac(m).ok())
                    .is_some_and(|m| m == self.mac);
                ok = ex.len() == wifi_keys.len()
                    && wifi_keys.iter().all(|k| ex.contains_key(*k))
                    && ex.get("sn").and_then(Value::as_str) == Some(self.serial.as_str())
                    && ex_mac_ok;
            }
        }
        if !ok {
            return Err(self.fail("bind_payload_not_authorized"));
        }
        self.pending_bind = Some(step);
        self.advance(step)
    }

    /// Record bind reply without raising so caller's journal can classify server refusals as `rejected`.
    pub fn record_bind_response(&mut self, reply: &Value) {
        let Some(step) = self.pending_bind.take() else {
            self.mark_failed("bind_not_accepted");
            return;
        };
        let Some(obj) = reply.as_object() else {
            self.mark_failed("bind_not_accepted");
            return;
        };
        if obj.get("code").and_then(Value::as_i64) != Some(100000) {
            self.mark_failed("bind_not_accepted");
            return;
        }
        let Some(data) = obj.get("data").and_then(Value::as_object) else {
            self.mark_failed("bind_not_accepted");
            return;
        };
        if step == "BIND_1" {
            let (Some(host), Some(ota)) = (
                data.get("ugreenHost").and_then(Value::as_str),
                data.get("otaUri").and_then(Value::as_str),
            ) else {
                self.mark_failed("bind_response_incomplete");
                return;
            };
            self.host = Some(host.to_string());
            self.ota = Some(ota.to_string());
        } else {
            let (Some(enc), Some(pk), Some(nonce)) = (
                data.get("encryptData").and_then(Value::as_str),
                data.get("tempPublicKey").and_then(Value::as_str),
                data.get("nonce").and_then(Value::as_str),
            ) else {
                self.mark_failed("bind_response_incomplete");
                return;
            };
            self.license = Some((enc.to_string(), pk.to_string(), nonce.to_string()));
        }
    }

    pub fn bind_failed(&mut self) {
        self.pending_bind = None;
        self.mark_failed("bind_outcome_unknown");
    }
}

/// Product path: durably consume a random in-app user confirmation nonce in `BindJournal`,
/// append `user_confirmation_consumed` to `setup-audit.jsonl`, and open a `WriteScope`.
pub fn open_user_confirmed_scope(
    pin: &TargetPin,
    journal: &BindJournal,
    workflow: &str,
    wifi: WifiCredentials,
    signaling_domain: &str,
    audit_path: PathBuf,
    clock: Option<Box<dyn Fn() -> f64 + Send + Sync>>,
) -> Result<WriteScope, OnboardingError> {
    if !journal.durable || pin.serial.len() != 17 || pin.product_id != X783_PRODUCT {
        return Err(OnboardingError::state(
            "user_confirmed_setup_requires_durable_journal_and_x783",
        ));
    }
    let clock_fn: Box<dyn Fn() -> f64 + Send + Sync> =
        clock.unwrap_or_else(|| Box::new(now_epoch_s));
    let now = (clock_fn)();
    let fingerprint = pin.fingerprint()?;
    let canon_mac = canonical_mac(&pin.mac)?;

    let mut nonce_bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = hex::encode(nonce_bytes);
    let confirmation = serde_json::json!({
        "created_at": now,
        "kind": "x783-user-confirmed-setup-v1",
        "mac": canon_mac,
        "nonce": nonce,
        "serial": pin.serial,
        "target_fingerprint": fingerprint,
    });
    let digest = sha256_hex(&serde_json::to_vec(&confirmation).unwrap_or_default());

    journal.consume_authorization(&nonce, &digest, workflow, now)?;
    append_audit(
        &audit_path,
        "user_confirmation_consumed",
        &[
            ("authorization_sha256", Value::from(digest.clone())),
            ("nonce_sha256", Value::from(sha256_hex(nonce.as_bytes()))),
            ("target_fingerprint", Value::from(fingerprint)),
        ],
        now,
    )?;

    Ok(WriteScope {
        digest,
        serial: pin.serial.clone(),
        mac: canon_mac,
        wifi,
        signaling_domain: signaling_domain.to_string(),
        audit_path,
        deadline: now + RUN_DEADLINE_S,
        clock: clock_fn,
        index: 0,
        approved: None,
        pending_bind: None,
        host: None,
        ota: None,
        license: None,
        closed: false,
        failed_reason: None,
    })
}
