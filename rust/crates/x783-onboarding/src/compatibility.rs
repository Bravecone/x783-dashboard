//! Reviewed native cryptographic implementations of UGREEN CONNECT (`zc-arm64-v1`, `zc-arm64-v2`)
//! and KAT self-test.
//!
//! Authenticity (official metadata/host, APK Signature Scheme v2, pinned signer, package identity)
//! is checked separately in `package_review` and `official_download`.

use aes::Aes256;
use cbc::cipher::{BlockEncryptMut, KeyIvInit};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::crypto::TrafficCipher;
use crate::error::OnboardingError;

pub const LIBRARY_MEMBER: &str = "lib/arm64-v8a/libugreen_connect_crypto.so";
pub const LIBRARY_SHA256: &str =
    "7e504cada20d654738e51f3a2403664e3e7f0f9ab967e7019dca907f634e345a";
pub const LIBRARY_SIZE: usize = 8104;
pub const FACTOR_VA: u64 = 0x8B0;

pub const LIBRARY_V2_SHA256: &str =
    "4ef8ba40d6f1ab92cce54258323beafeaf9245f52451b1ab28cb569c466a976e";
pub const LIBRARY_V2_SIZE: usize = 8792;
pub const FACTOR_VA_V2: u64 = 0x910;

pub const COMPANION_MEMBER: &str = "lib/arm64-v8a/libugreen_crypto.so";
pub const COMPANION_SHA256: &str =
    "6f660abc9f68876b20988dfd86400e412635451cc6890e29805cf9d792a2d4fa";
pub const COMPANION_SIZE: usize = 17056;

pub const EXTRACTION_PROFILE: &str = "elf64-aarch64/pt-load/va-0x8b0/16";
pub const EXTRACTION_PROFILE_V2: &str = "elf64-aarch64/pt-load/va-0x910/16";

pub const SIGNER_PLAY: &str =
    "ef2a43159fc3ae075322ecc18858311b7b8a8f596622a6146ce2ec858fa3723f";
pub const SIGNER_DIRECT: &str =
    "b7e772df91cb646e638fd077089373faa62acfd3834dba46a156a3d858222539";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Implementation {
    pub profile: &'static str,
    pub library_size: usize,
    pub library_sha256: &'static str,
    pub companion_size: usize,
    pub companion_sha256: &'static str,
    pub factor_va: u64,
    pub extraction: &'static str,
    pub evidence: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownRelease {
    pub package: &'static str,
    pub version_name: &'static str,
    pub version_code: i64,
    pub file_size: u64,
    pub apk_sha256: &'static str,
    pub signer_sha256: &'static str,
    pub profile: &'static str,
    pub evidence: &'static str,
}

pub const ZC_ARM64_V1: Implementation = Implementation {
    profile: "zc-arm64-v1",
    library_size: LIBRARY_SIZE,
    library_sha256: LIBRARY_SHA256,
    companion_size: COMPANION_SIZE,
    companion_sha256: COMPANION_SHA256,
    factor_va: FACTOR_VA,
    extraction: EXTRACTION_PROFILE,
    evidence: "notes/APK_DEPENDENCY_AUDIT_2026-10-25.md (Ghidra callback VA 0xeac reads VA 0x8b0; 223/223 native KAT vectors)",
};

pub const ZC_ARM64_V2: Implementation = Implementation {
    profile: "zc-arm64-v2",
    library_size: LIBRARY_V2_SIZE,
    library_sha256: LIBRARY_V2_SHA256,
    companion_size: COMPANION_SIZE,
    companion_sha256: COMPANION_SHA256,
    factor_va: FACTOR_VA_V2,
    extraction: EXTRACTION_PROFILE_V2,
    evidence: "notes/APK_COMPATIBILITY.md & analysis/apk_provenance_20261219 (Ghidra 12.2 callback VA 0xf94 reads VA 0x910; companion byte-identical to zc-arm64-v1)",
};

pub const IMPLEMENTATIONS: &[Implementation] = &[ZC_ARM64_V1, ZC_ARM64_V2];

pub const KNOWN_RELEASES: &[KnownRelease] = &[
    KnownRelease {
        package: "com.ugreen.aiot.connect",
        version_name: "1.5.0.4",
        version_code: 60,
        file_size: 76_747_058,
        apk_sha256: "520757efa40e4583e7966c805258337a1f79fc2d8ea3402f52bf06d95135f5bf",
        signer_sha256: SIGNER_DIRECT,
        profile: "zc-arm64-v1",
        evidence: "analysis/apk_provenance_20261025",
    },
    KnownRelease {
        package: "com.ugreen.iot.connect",
        version_name: "1.5.0.4",
        version_code: 60,
        file_size: 76_727_239,
        apk_sha256: "cc9e83eef20937f46b7ac2ed6b8ac6f9d5b080814078a3b3454a2850d81d4009",
        signer_sha256: SIGNER_DIRECT,
        profile: "zc-arm64-v1",
        evidence: "analysis/apk_provenance_20261025",
    },
    KnownRelease {
        package: "com.ugreen.aiot.connect",
        version_name: "1.5.2.0",
        version_code: 63,
        file_size: 76_787_618,
        apk_sha256: "48a1758eca1b3c77160e25cf36efc099e4bd2ee45a0f7edfef3cc5cfe68d4b10",
        signer_sha256: SIGNER_DIRECT,
        profile: "zc-arm64-v1",
        evidence: "analysis/apk_provenance_20261026",
    },
    KnownRelease {
        package: "com.ugreen.aiot.connect",
        version_name: "1.7.0.9",
        version_code: 78,
        file_size: 83_632_679,
        apk_sha256: "d687b4b7627843309e7abb3826196a3e15d7a9d32a6b55f2d6810ffe47e2ec41",
        signer_sha256: SIGNER_DIRECT,
        profile: "zc-arm64-v2",
        evidence: "analysis/apk_provenance_20261219",
    },
];

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn ct_eq_hex(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// Match both ARM64 libraries byte-identically against the reviewed implementation list.
pub fn implementation_for_list<'a>(
    implementations: &'a [Implementation],
    library: &[u8],
    companion: Option<&[u8]>,
) -> Option<&'a Implementation> {
    let companion = companion?;
    let lib_hash = sha256_hex(library);
    let comp_hash = sha256_hex(companion);
    implementations.iter().find(|impl_entry| {
        library.len() == impl_entry.library_size
            && ct_eq_hex(&lib_hash, impl_entry.library_sha256)
            && companion.len() == impl_entry.companion_size
            && ct_eq_hex(&comp_hash, impl_entry.companion_sha256)
    })
}

pub fn implementation_for(library: &[u8], companion: Option<&[u8]>) -> Option<&'static Implementation> {
    implementation_for_list(IMPLEMENTATIONS, library, companion)
}

pub fn known_release(
    package: &str,
    version_code: Option<i64>,
    apk_sha256: &str,
) -> Option<&'static KnownRelease> {
    let vc = version_code?;
    KNOWN_RELEASES.iter().find(|r| {
        r.package == package && r.version_code == vc && ct_eq_hex(r.apk_sha256, apk_sha256)
    })
}

/// Known-answer self-test of SHA-256 (FIPS 180-2 "abc"), AES-256-CBC (NIST SP 800-38A F.2.5),
/// and `TrafficCipher` PKCS#7 round-trip. Public standard vectors only.
pub fn crypto_self_test() -> Result<(), OnboardingError> {
    let sha_ok =
        sha256_hex(b"abc") == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    let key = hex::decode("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4")
        .map_err(|_| OnboardingError::crypto("crypto_self_test_failed"))?;
    let iv = hex::decode("000102030405060708090a0b0c0d0e0f")
        .map_err(|_| OnboardingError::crypto("crypto_self_test_failed"))?;
    let plain = hex::decode("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51")
        .map_err(|_| OnboardingError::crypto("crypto_self_test_failed"))?;
    let expected = hex::decode("f58c4c04d6e5f1ba779eabfb5f7bfbd69cfc4e967edb808d679f777bc6702c7d")
        .map_err(|_| OnboardingError::crypto("crypto_self_test_failed"))?;

    type Aes256CbcEnc = cbc::Encryptor<Aes256>;
    let mut raw_buf = plain.clone();
    let enc = Aes256CbcEnc::new_from_slices(&key, &iv)
        .map_err(|_| OnboardingError::crypto("crypto_self_test_failed"))?;
    let aes_out = enc
        .encrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut raw_buf, 32)
        .map_err(|_| OnboardingError::crypto("crypto_self_test_failed"))?;
    let aes_ok = aes_out == expected.as_slice();

    let mut cipher = TrafficCipher::new(&key, &iv)
        .map_err(|_| OnboardingError::crypto("crypto_self_test_failed"))?;
    let sealed = cipher
        .encrypt(&plain)
        .map_err(|_| OnboardingError::crypto("crypto_self_test_failed"))?;
    let decrypted = cipher
        .decrypt(&sealed)
        .map_err(|_| OnboardingError::crypto("crypto_self_test_failed"))?;
    cipher.close();

    let roundtrip = sealed.len() == 48 && sealed[..32] == expected[..] && decrypted == plain;
    if !(sha_ok && aes_ok && roundtrip) {
        return Err(OnboardingError::crypto("crypto_self_test_failed"));
    }
    Ok(())
}
