//! Faithful ZC AES-256-CBC + PKCS#7 session compatibility (NOT AEAD; IV resets per message).

use std::fmt;
use std::path::PathBuf;
use std::sync::Mutex;

use aes::Aes256;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use x783_core::dpapi::{FACTOR_LEN, FactorStore};
use zeroize::Zeroizing;

use crate::error::OnboardingError;
use crate::framing::{Frame, QUERY};

type Aes256CbcEnc = cbc::Encryptor<Aes256>;
type Aes256CbcDec = cbc::Decryptor<Aes256>;

/// Provider of the 16-byte ZC derivation factor.
pub trait FactorProvider: Send + Sync {
    fn load(&self) -> Result<Zeroizing<[u8; FACTOR_LEN]>, OnboardingError>;
}

/// In-memory factor provider for synthetic tests (never holds UGREEN material in tracked code).
pub struct MemoryFactor {
    value: Mutex<Option<Zeroizing<[u8; FACTOR_LEN]>>>,
}

impl fmt::Debug for MemoryFactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<MemoryFactor redacted>")
    }
}

impl MemoryFactor {
    pub fn new(bytes: &[u8]) -> Result<Self, OnboardingError> {
        if bytes.len() != FACTOR_LEN {
            return Err(OnboardingError::crypto("invalid_factor_length"));
        }
        let mut arr = [0u8; FACTOR_LEN];
        arr.copy_from_slice(bytes);
        Ok(Self {
            value: Mutex::new(Some(Zeroizing::new(arr))),
        })
    }

    pub fn close(&self) {
        let mut guard = self.value.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

impl FactorProvider for MemoryFactor {
    fn load(&self) -> Result<Zeroizing<[u8; FACTOR_LEN]>, OnboardingError> {
        let guard = self.value.lock().unwrap_or_else(|e| e.into_inner());
        let val = guard
            .as_ref()
            .ok_or_else(|| OnboardingError::crypto("material_load_failed"))?;
        Ok(Zeroizing::new(**val))
    }
}

/// Dashboard DPAPI-backed factor provider (`factor.dpapi`, verified at import/download time).
pub struct ImportedFactor {
    path: PathBuf,
}

impl fmt::Debug for ImportedFactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<ImportedFactor redacted>")
    }
}

impl ImportedFactor {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn available(&self) -> bool {
        self.path.exists()
    }
}

impl FactorProvider for ImportedFactor {
    fn load(&self) -> Result<Zeroizing<[u8; FACTOR_LEN]>, OnboardingError> {
        let store = FactorStore::new(&self.path);
        let raw = store
            .load()
            .map_err(|_| OnboardingError::crypto("material_load_failed"))?;
        if raw.len() != FACTOR_LEN {
            return Err(OnboardingError::crypto("invalid_factor_length"));
        }
        let mut arr = [0u8; FACTOR_LEN];
        arr.copy_from_slice(&raw);
        Ok(Zeroizing::new(arr))
    }
}

/// Session traffic cipher (`D = SHA256(S || R1 || R2)`, `K = D[0..32]`, `IV = D[16..32]`).
pub struct TrafficCipher {
    key: Option<Zeroizing<[u8; 32]>>,
    iv: Option<Zeroizing<[u8; 16]>>,
}

impl fmt::Debug for TrafficCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<TrafficCipher redacted>")
    }
}

impl TrafficCipher {
    pub fn new(key: &[u8], iv: &[u8]) -> Result<Self, OnboardingError> {
        if key.len() != 32 || iv.len() != 16 {
            return Err(OnboardingError::crypto("invalid_key_material"));
        }
        let mut k = [0u8; 32];
        let mut v = [0u8; 16];
        k.copy_from_slice(key);
        v.copy_from_slice(iv);
        Ok(Self {
            key: Some(Zeroizing::new(k)),
            iv: Some(Zeroizing::new(v)),
        })
    }

    pub fn derive(factor: &[u8], r1: &[u8], r2: &[u8]) -> Result<Self, OnboardingError> {
        if factor.len() != 16 || r1.len() != 16 || r2.len() != 16 {
            return Err(OnboardingError::crypto("invalid_factor_length"));
        }
        let mut hasher = Sha256::new();
        hasher.update(factor);
        hasher.update(r1);
        hasher.update(r2);
        let digest = Zeroizing::new(hasher.finalize().to_vec());
        Self::new(&digest[..32], &digest[16..32])
    }

    pub fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>, OnboardingError> {
        let key = self
            .key
            .as_ref()
            .ok_or_else(|| OnboardingError::crypto("cipher_closed"))?;
        let iv = self
            .iv
            .as_ref()
            .ok_or_else(|| OnboardingError::crypto("cipher_closed"))?;
        let enc = Aes256CbcEnc::new((&**key).into(), (&**iv).into());
        Ok(enc.encrypt_padded_vec_mut::<Pkcs7>(plaintext))
    }

    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, OnboardingError> {
        if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
            self.close();
            return Err(OnboardingError::crypto("invalid_ciphertext_length"));
        }
        let (key, iv) = match (self.key.as_ref(), self.iv.as_ref()) {
            (Some(k), Some(v)) => (&**k, &**v),
            _ => return Err(OnboardingError::crypto("cipher_closed")),
        };
        let dec = Aes256CbcDec::new(key.into(), iv.into());
        match dec.decrypt_padded_vec_mut::<Pkcs7>(ciphertext) {
            Ok(plain) => Ok(plain),
            Err(_) => {
                self.close();
                Err(OnboardingError::crypto("invalid_ciphertext"))
            }
        }
    }

    pub fn close(&mut self) {
        self.key = None;
        self.iv = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    New,
    ChallengeSent,
    Active,
    Closed,
}

type RngFn = Box<dyn FnMut(usize) -> Vec<u8> + Send>;

pub struct EncryptedSession {
    provider: std::sync::Arc<dyn FactorProvider>,
    random_bytes: RngFn,
    r1: Option<Zeroizing<[u8; 16]>>,
    traffic: Option<TrafficCipher>,
    pub state: SessionState,
}

impl fmt::Debug for EncryptedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncryptedSession")
            .field("state", &self.state)
            .finish()
    }
}

impl EncryptedSession {
    pub fn new(provider: std::sync::Arc<dyn FactorProvider>) -> Self {
        Self::with_rng(provider, |n| {
            let mut buf = vec![0u8; n];
            rand::rngs::OsRng.fill_bytes(&mut buf);
            buf
        })
    }

    pub fn with_rng<F>(provider: std::sync::Arc<dyn FactorProvider>, rng: F) -> Self
    where
        F: FnMut(usize) -> Vec<u8> + Send + 'static,
    {
        Self {
            provider,
            random_bytes: Box::new(rng),
            r1: None,
            traffic: None,
            state: SessionState::New,
        }
    }

    pub fn begin(&mut self) -> Result<Frame, OnboardingError> {
        if self.state != SessionState::New {
            self.close();
            return Err(OnboardingError::state("handshake_already_started"));
        }
        let random1 = (self.random_bytes)(16);
        if random1.len() != 16 {
            self.close();
            return Err(OnboardingError::crypto("invalid_random_length"));
        }
        let mut r1 = [0u8; 16];
        r1.copy_from_slice(&random1);
        self.r1 = Some(Zeroizing::new(r1));
        self.state = SessionState::ChallengeSent;
        Ok(Frame::new(QUERY, 0xFF, random1))
    }

    pub fn accept(&mut self, response: &Frame) -> Result<(), OnboardingError> {
        if self.state != SessionState::ChallengeSent {
            self.close();
            return Err(OnboardingError::state("unexpected_handshake"));
        }
        let res: Result<(), OnboardingError> = (|| {
            if (response.sof, response.cmd, response.data.len()) != (QUERY, 0xFF, 64) {
                return Err(OnboardingError::crypto("invalid_handshake_response"));
            }
            let factor = self.provider.load()?;
            let r1 = self
                .r1
                .as_ref()
                .ok_or_else(|| OnboardingError::state("unexpected_handshake"))?;
            let r2 = &response.data[..16];
            let ciphertext = &response.data[16..];
            let mut cipher = TrafficCipher::derive(&*factor, &**r1, r2)?;
            let plain = Zeroizing::new(cipher.decrypt(ciphertext)?);
            let mut expected = Zeroizing::new([0u8; 32]);
            expected[..16].copy_from_slice(&**r1);
            expected[16..].copy_from_slice(r2);
            if plain.len() != 32 || !bool::from(plain.as_slice().ct_eq(&expected[..])) {
                return Err(OnboardingError::crypto("handshake_echo_mismatch"));
            }
            self.r1 = None;
            self.traffic = Some(cipher);
            self.state = SessionState::Active;
            Ok(())
        })();
        if res.is_err() {
            self.close();
            return Err(OnboardingError::crypto("handshake_rejected"));
        }
        Ok(())
    }

    pub fn encrypt(&mut self, frame: &Frame) -> Result<Frame, OnboardingError> {
        self.require_active()?;
        if frame.cmd == 0xFF {
            self.close();
            return Err(OnboardingError::crypto("unexpected_session_command"));
        }
        let cipher = self
            .traffic
            .as_ref()
            .ok_or_else(|| OnboardingError::state("session_not_active"))?;
        let ct = cipher.encrypt(&frame.data)?;
        Ok(Frame::new(frame.sof, frame.cmd, ct))
    }

    pub fn decrypt(&mut self, frame: &Frame) -> Result<Frame, OnboardingError> {
        self.require_active()?;
        if frame.cmd == 0xFF {
            self.close();
            return Err(OnboardingError::crypto("unexpected_session_command"));
        }
        let cipher = self
            .traffic
            .as_mut()
            .ok_or_else(|| OnboardingError::state("session_not_active"))?;
        match cipher.decrypt(&frame.data) {
            Ok(pt) => Ok(Frame::new(frame.sof, frame.cmd, pt)),
            Err(err) => {
                self.close();
                Err(err)
            }
        }
    }

    fn require_active(&self) -> Result<(), OnboardingError> {
        if self.state != SessionState::Active {
            return Err(OnboardingError::state("session_not_active"));
        }
        Ok(())
    }

    pub fn close(&mut self) {
        self.r1 = None;
        if let Some(mut c) = self.traffic.take() {
            c.close();
        }
        self.state = SessionState::Closed;
    }
}

impl Drop for EncryptedSession {
    fn drop(&mut self) {
        self.close();
    }
}
