//! RSA PKCS#1 v1.5 login payload encryption matching `desktop/x783_dashboard/cloud/rsa.py`.
//!
//! Enforces `MIN_KEY_BITS = 2048` and serializes compact UTF-8 JSON `{"email":...,"password":...}`
//! encrypted with `RSA/ECB/PKCS1Padding` (`rsa::Pkcs1v15Encrypt`), returning standard base64.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rsa::pkcs8::DecodePublicKey;
use rsa::traits::PublicKeyParts;
use rsa::{Pkcs1v15Encrypt, RsaPublicKey};
use zeroize::Zeroizing;

use crate::error::CloudError;

pub const MIN_KEY_BITS: usize = 2048;

/// Parse a base64 DER or PEM SubjectPublicKeyInfo RSA public key with `>= 2048` bits.
pub fn parse_rsa_public_key(raw: &str) -> Result<RsaPublicKey, CloudError> {
    let cleaned: String = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    if cleaned.is_empty() {
        return Err(CloudError::Auth("missing server public key".into()));
    }
    let der = STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|_| CloudError::Auth("invalid server public key encoding".into()))?;
    let key = RsaPublicKey::from_public_key_der(&der)
        .map_err(|_| CloudError::Auth("invalid RSA public key".into()))?;
    if key.size() * 8 < MIN_KEY_BITS {
        return Err(CloudError::Auth(format!(
            "server RSA key too short ({} bits < {MIN_KEY_BITS})",
            key.size() * 8
        )));
    }
    Ok(key)
}

/// Encrypt `{"email":<email>,"password":<password>}` using RSA PKCS#1 v1.5 and base64-encode.
pub fn encrypt_login(public_key_b64: &str, email: &str, password: &str) -> Result<String, CloudError> {
    let key = parse_rsa_public_key(public_key_b64)?;
    let payload = Zeroizing::new(
        serde_json::to_vec(&serde_json::json!({
            "email": email,
            "password": password,
        }))
        .map_err(|_| CloudError::Auth("failed to encode login payload".into()))?,
    );
    let mut rng = rand::rngs::OsRng;
    let encrypted = key
        .encrypt(&mut rng, Pkcs1v15Encrypt, &payload)
        .map_err(|_| CloudError::Auth("RSA encryption failed".into()))?;
    Ok(STANDARD.encode(encrypted))
}
