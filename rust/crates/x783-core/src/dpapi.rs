//! Hardened Windows DPAPI credential stores with byte-exact Python interoperability.
//!
//! Preserves exact entropy bytes, JSON schemas, crash-safe rotation recovery, and zeroization:
//! - [`CloudSessionStore`] (`cloud-session.bin`, matching `desktop/x783_dashboard/cloud/securestore.py`)
//! - [`AccountSessionStore`] (`account-session.bin`, matching `desktop/x783_dashboard/cloud/accountstore.py`)
//! - [`FactorStore`] (`factor.dpapi`, matching `onboarding/x783_onboarding/material.py`)

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use thiserror::Error;
use zeroize::Zeroizing;

pub const CLOUD_ENTROPY: &[u8] = b"UGREEN X783 Dashboard / cloud monitoring session / v1";
pub const CLOUD_FILE_NAME: &str = "cloud-session.bin";
pub const CLOUD_VERSION: i64 = 1;

pub const ACCOUNT_ENTROPY: &[u8] = b"UGREEN X783 Dashboard / UGREEN account session / v1";
pub const ACCOUNT_FILE_NAME: &str = "account-session.bin";
pub const ACCOUNT_VERSION: i64 = 1;
const ACCOUNT_IDENTITIES: &[&str] = &["app", "web"];
const ACCOUNT_REGIONS: &[&str] = &["europe", "america", "asia", "china"];
const MAX_ACCOUNT_FILE_BYTES: u64 = 1024 * 1024;

pub const FACTOR_MAGIC: &[u8] = b"X783F1\0";
pub const FACTOR_FILE_NAME: &str = "factor.dpapi";
pub const FACTOR_LEN: usize = 16;
const MAX_FACTOR_FILE_BYTES: usize = 65_536;

static CLOUD_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static ACCOUNT_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[derive(Debug, Error)]
pub enum DpapiError {
    #[error("Windows DPAPI is not available on this platform")]
    Unavailable,
    #[error("DPAPI {op} failed (Win32 error {code})")]
    Win32 { op: &'static str, code: u32 },
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid data: {0}")]
    InvalidData(String),
}

pub const fn available() -> bool {
    cfg!(windows)
}

fn now_epoch_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

#[cfg(windows)]
fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Current-user Windows DPAPI protect/unprotect (`CRYPTPROTECT_UI_FORBIDDEN = 0x1`) with buffer zeroing.
#[cfg(windows)]
pub fn dpapi_crypt(
    data: &[u8],
    entropy: Option<&[u8]>,
    description: Option<&str>,
    protect: bool,
) -> Result<Zeroizing<Vec<u8>>, DpapiError> {
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    let mut src_buf = Zeroizing::new(data.to_vec());
    let mut ent_buf = entropy.map(|e| Zeroizing::new(e.to_vec()));
    let desc_wide = if protect {
        description.map(wide_nul)
    } else {
        None
    };

    let src_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(src_buf.len())
            .map_err(|_| DpapiError::InvalidData("input too large".into()))?,
        pbData: src_buf.as_mut_ptr(),
    };
    let mut ent_blob = ent_buf.as_mut().map(|b| CRYPT_INTEGER_BLOB {
        cbData: b.len() as u32,
        pbData: b.as_mut_ptr(),
    });
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };

    let ent_ptr = ent_blob
        .as_mut()
        .map_or(std::ptr::null_mut(), |b| b as *mut CRYPT_INTEGER_BLOB);
    let desc_ptr = desc_wide
        .as_ref()
        .map_or(std::ptr::null(), |w| w.as_ptr());

    let ok = unsafe {
        if protect {
            CryptProtectData(
                &src_blob,
                desc_ptr,
                ent_ptr,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        } else {
            CryptUnprotectData(
                &src_blob,
                std::ptr::null_mut(),
                ent_ptr,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        }
    };

    if ok == 0 {
        let code = unsafe { GetLastError() };
        if !out_blob.pbData.is_null() {
            unsafe {
                std::ptr::write_bytes(out_blob.pbData, 0, out_blob.cbData as usize);
                LocalFree(out_blob.pbData as _);
            }
        }
        return Err(DpapiError::Win32 {
            op: if protect { "protect" } else { "unprotect" },
            code,
        });
    }

    let result = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
        Zeroizing::new(Vec::new())
    } else {
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
        let copy = Zeroizing::new(slice.to_vec());
        // Wipe OS-allocated plaintext/ciphertext buffer before freeing.
        unsafe {
            let mut_slice =
                std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
            zeroize::Zeroize::zeroize(mut_slice);
            LocalFree(out_blob.pbData as _);
        }
        copy
    };
    Ok(result)
}

#[cfg(not(windows))]
pub fn dpapi_crypt(
    _data: &[u8],
    _entropy: Option<&[u8]>,
    _description: Option<&str>,
    _protect: bool,
) -> Result<Zeroizing<Vec<u8>>, DpapiError> {
    Err(DpapiError::Unavailable)
}

/// Atomic file replacement with `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH` on Windows.
#[cfg(windows)]
fn atomic_replace(source: &Path, target: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let src = wide_nul(&source.to_string_lossy());
    let dst = wide_nul(&target.to_string_lossy());
    let ok = unsafe {
        MoveFileExW(
            src.as_ptr(),
            dst.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn atomic_replace(source: &Path, target: &Path) -> io::Result<()> {
    fs::rename(source, target)
}

fn suffix_path(base: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", base.display()))
}

// ----------------------------------------------------------------------------- CloudSessionStore
/// Crash-safe encrypted gateway session store (`cloud-session.bin`).
pub struct CloudSessionStore;

impl CloudSessionStore {
    pub fn path(folder: &Path) -> PathBuf {
        folder.join(CLOUD_FILE_NAME)
    }

    fn decrypt_file(file: &Path) -> Option<Map<String, Value>> {
        let blob = fs::read(file).ok()?;
        let plain = dpapi_crypt(&blob, Some(CLOUD_ENTROPY), None, false).ok()?;
        let val: Value = serde_json::from_slice(&plain).ok()?;
        let map = val.as_object()?.clone();
        if map.get("version").and_then(Value::as_i64) != Some(CLOUD_VERSION) {
            return None;
        }
        Some(map)
    }

    fn existing_seq(folder: &Path) -> i64 {
        let target = Self::path(folder);
        let mut best = 0i64;
        for candidate in [
            target.clone(),
            suffix_path(&target, ".pending"),
            suffix_path(&target, ".tmp"),
        ] {
            if let Some(map) = Self::decrypt_file(&candidate)
                && let Some(seq) = map.get("_seq").and_then(Value::as_i64)
                && seq > best
            {
                best = seq;
            }
        }
        best
    }

    /// Save gateway session ciphertext with `.tmp -> .pending -> target` rotation durability.
    pub fn save(folder: &Path, session: &Map<String, Value>) -> Result<bool, DpapiError> {
        if !available() {
            return Ok(false);
        }
        let _guard = CLOUD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let seq = Self::existing_seq(folder) + 1;
        let mut envelope = session.clone();
        envelope.insert("version".into(), Value::Number(CLOUD_VERSION.into()));
        envelope.insert("saved".into(), serde_json::json!(now_epoch_s()));
        envelope.insert("_seq".into(), Value::Number(seq.into()));

        let plain = Zeroizing::new(
            serde_json::to_vec(&Value::Object(envelope))
                .map_err(|e| DpapiError::InvalidData(e.to_string()))?,
        );
        let encrypted = dpapi_crypt(&plain, Some(CLOUD_ENTROPY), Some("x783 cloud session"), true)?;

        fs::create_dir_all(folder)?;
        let target = Self::path(folder);
        let tmp = suffix_path(&target, ".tmp");
        let pending = suffix_path(&target, ".pending");

        let write_res: io::Result<()> = (|| {
            let mut f = File::create(&tmp)?;
            f.write_all(&encrypted)?;
            f.flush()?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(DpapiError::Io(err));
        }

        atomic_replace(&tmp, &pending)?;
        atomic_replace(&pending, &target)?;
        Ok(true)
    }

    /// Load the highest-ranked valid gateway session (`(generation, _seq, saved, staging_priority)`),
    /// recovering any interrupted rotation and stripping internal `_seq`.
    pub fn load(folder: &Path) -> Option<Map<String, Value>> {
        if !available() {
            return None;
        }
        let _guard = CLOUD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let target = Self::path(folder);
        let pending = suffix_path(&target, ".pending");
        let tmp = suffix_path(&target, ".tmp");

        struct Candidate {
            generation: i64,
            seq: i64,
            stamp: f64,
            prio: u8,
            path: PathBuf,
            map: Map<String, Value>,
        }
        let mut candidates: Vec<Candidate> = Vec::new();
        for (prio, file) in [(0u8, target.clone()), (1u8, pending.clone()), (2u8, tmp.clone())] {
            let Some(map) = Self::decrypt_file(&file) else {
                continue;
            };
            let stamp = match map.get("saved") {
                None => 0.0,
                Some(Value::Number(n)) => match n.as_f64() {
                    Some(f) if f.is_finite() => f,
                    _ => continue,
                },
                Some(_) => continue,
            };
            let generation = map
                .get("gateway")
                .and_then(Value::as_object)
                .and_then(|g| g.get("generation"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let seq = map.get("_seq").and_then(Value::as_i64).unwrap_or(0);
            candidates.push(Candidate {
                generation,
                seq,
                stamp,
                prio,
                path: file,
                map,
            });
        }

        if candidates.is_empty() {
            return None;
        }

        candidates.sort_by(|a, b| {
            a.generation
                .cmp(&b.generation)
                .then_with(|| a.seq.cmp(&b.seq))
                .then_with(|| a.stamp.total_cmp(&b.stamp))
                .then_with(|| a.prio.cmp(&b.prio))
        });

        let winner = candidates.pop()?;
        let mut winner_path = winner.path;
        let mut session = winner.map;
        if winner_path != target {
            if winner_path == tmp && atomic_replace(&tmp, &pending).is_ok() {
                winner_path = pending;
            }
            let _ = atomic_replace(&winner_path, &target);
        }
        session.remove("_seq");
        Some(session)
    }

    pub fn delete(folder: &Path) {
        let _guard = CLOUD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let target = Self::path(folder);
        for suffix in ["", ".pending", ".tmp"] {
            let _ = fs::remove_file(suffix_path(&target, suffix));
        }
    }
}

// ----------------------------------------------------------------------------- AccountSessionStore
#[derive(Debug, Clone, PartialEq)]
pub enum AccountLoadOutcome {
    Missing,
    Ok(Map<String, Value>),
    Unreadable,
}

/// Separate DPAPI store for the UGREEN CONNECT app-identity account session (`account-session.bin`).
pub struct AccountSessionStore;

impl AccountSessionStore {
    pub fn path(folder: &Path) -> PathBuf {
        folder.join(ACCOUNT_FILE_NAME)
    }

    fn is_printable_ascii(s: &str, limit: usize) -> bool {
        s.len() <= limit && s.bytes().all(|b| (0x21..=0x7E).contains(&b))
    }

    /// Exact schema validator matching `accountstore.valid()`.
    pub fn valid(record: &Map<String, Value>) -> bool {
        if record.get("version").and_then(Value::as_i64) != Some(ACCOUNT_VERSION) {
            return false;
        }
        let Some(identity) = record.get("identity").and_then(Value::as_str) else {
            return false;
        };
        let Some(region) = record.get("region").and_then(Value::as_str) else {
            return false;
        };
        let Some(user_id) = record.get("user_id").and_then(Value::as_str) else {
            return false;
        };
        let Some(country) = record.get("country").and_then(Value::as_str) else {
            return false;
        };
        let Some(email) = record.get("email").and_then(Value::as_str) else {
            return false;
        };
        let Some(token) = record.get("token").and_then(Value::as_str) else {
            return false;
        };
        let Some(refresh_token) = record.get("refresh_token").and_then(Value::as_str) else {
            return false;
        };
        let Some(expires_at) = record.get("expires_at").and_then(Value::as_f64) else {
            return false;
        };
        let Some(ended) = record.get("ended").and_then(Value::as_str) else {
            return false;
        };
        let Some(serial_val) = record.get("serial") else {
            return false;
        };
        let serial_is_int = match serial_val {
            Value::Number(n) => n.is_i64() || n.is_u64(),
            _ => false,
        };

        let country_ok = country.len() <= 2 && country.bytes().all(|b| b.is_ascii_uppercase());
        let ok = ACCOUNT_IDENTITIES.contains(&identity)
            && ACCOUNT_REGIONS.contains(&region)
            && Self::is_printable_ascii(user_id, 128)
            && country_ok
            && email.len() <= 254
            && Self::is_printable_ascii(token, 8192)
            && Self::is_printable_ascii(refresh_token, 8192)
            && expires_at.is_finite()
            && ended.len() <= 32
            && serial_is_int;
        ok && (token.is_empty() || !user_id.is_empty())
            && (!token.is_empty() || refresh_token.is_empty())
    }

    pub fn save(folder: &Path, record: &Map<String, Value>) -> Result<bool, DpapiError> {
        if !available() || folder.as_os_str().is_empty() {
            return Ok(false);
        }
        let _guard = ACCOUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut envelope = record.clone();
        envelope.insert("version".into(), Value::Number(ACCOUNT_VERSION.into()));
        envelope.insert("saved".into(), serde_json::json!(now_epoch_s()));

        let plain = Zeroizing::new(
            serde_json::to_vec(&Value::Object(envelope))
                .map_err(|e| DpapiError::InvalidData(e.to_string()))?,
        );
        let encrypted =
            dpapi_crypt(&plain, Some(ACCOUNT_ENTROPY), Some("x783 account session"), true)?;

        fs::create_dir_all(folder)?;
        let target = Self::path(folder);
        let tmp = suffix_path(&target, ".tmp");
        let write_res: io::Result<()> = (|| {
            let mut f = File::create(&tmp)?;
            f.write_all(&encrypted)?;
            f.flush()?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(DpapiError::Io(err));
        }
        atomic_replace(&tmp, &target)?;
        Ok(true)
    }

    pub fn load(folder: &Path) -> AccountLoadOutcome {
        if !available() || folder.as_os_str().is_empty() {
            return AccountLoadOutcome::Missing;
        }
        let _guard = ACCOUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let target = Self::path(folder);
        let f = match File::open(&target) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return AccountLoadOutcome::Missing,
            Err(_) => return AccountLoadOutcome::Unreadable,
        };
        let mut blob = Vec::new();
        if f.take(MAX_ACCOUNT_FILE_BYTES + 1)
            .read_to_end(&mut blob)
            .is_err()
        {
            return AccountLoadOutcome::Unreadable;
        }
        if blob.len() as u64 > MAX_ACCOUNT_FILE_BYTES {
            return AccountLoadOutcome::Unreadable;
        }
        let Ok(plain) = dpapi_crypt(&blob, Some(ACCOUNT_ENTROPY), None, false) else {
            return AccountLoadOutcome::Unreadable;
        };
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&plain) else {
            return AccountLoadOutcome::Unreadable;
        };
        if Self::valid(&map) {
            AccountLoadOutcome::Ok(map)
        } else {
            AccountLoadOutcome::Unreadable
        }
    }

    pub fn set_aside(folder: &Path) -> io::Result<()> {
        let _guard = ACCOUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let target = Self::path(folder);
        if target.exists() {
            fs::rename(&target, suffix_path(&target, ".unreadable"))?;
        }
        Ok(())
    }

    pub fn delete(folder: &Path) {
        let _guard = ACCOUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let target = Self::path(folder);
        for suffix in ["", ".tmp"] {
            let _ = fs::remove_file(suffix_path(&target, suffix));
        }
    }
}

// ----------------------------------------------------------------------------- FactorStore (A09)
/// DPAPI-protected 16-byte setup derivation factor store (`factor.dpapi`, magic `X783F1\0`).
pub struct FactorStore {
    pub path: PathBuf,
}

impl FactorStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Create-only atomic install via staging file + `fsync` + `hard_link` (Audit A09).
    pub fn store(&self, material: &[u8]) -> Result<(), DpapiError> {
        if material.len() != FACTOR_LEN {
            return Err(DpapiError::InvalidData("invalid_factor_length".into()));
        }
        if self.path.exists() {
            return Err(DpapiError::InvalidData("material_store_failed".into()));
        }
        let ciphertext = dpapi_crypt(material, None, None, true)?;
        let mut protected = Vec::with_capacity(FACTOR_MAGIC.len() + ciphertext.len());
        protected.extend_from_slice(FACTOR_MAGIC);
        protected.extend_from_slice(&ciphertext);

        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let pid = std::process::id();
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let fname = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| FACTOR_FILE_NAME.to_string());
        let staging = self
            .path
            .with_file_name(format!(".{fname}.{pid}.{}.tmp", &nonce[..12]));

        let res: Result<(), DpapiError> = (|| {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staging)?;
            f.write_all(&protected)?;
            f.flush()?;
            f.sync_all()?;
            drop(f);
            fs::hard_link(&staging, &self.path)?;
            Ok(())
        })();
        let _ = fs::remove_file(&staging);
        res
    }

    pub fn load(&self) -> Result<Zeroizing<Vec<u8>>, DpapiError> {
        let f = File::open(&self.path)?;
        let mut blob = Vec::new();
        f.take((MAX_FACTOR_FILE_BYTES + 1) as u64)
            .read_to_end(&mut blob)?;
        if blob.len() > MAX_FACTOR_FILE_BYTES || !blob.starts_with(FACTOR_MAGIC) {
            return Err(DpapiError::InvalidData("invalid_material_store".into()));
        }
        let raw = dpapi_crypt(&blob[FACTOR_MAGIC.len()..], None, None, false)?;
        if raw.len() != FACTOR_LEN {
            return Err(DpapiError::InvalidData("invalid_factor_length".into()));
        }
        Ok(raw)
    }
}
