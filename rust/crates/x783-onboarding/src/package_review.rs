//! Memory/stream-bounded Android package review: ZIP bounds, compiled AXML manifest,
//! full APK Signature Scheme v2 verification, reviewed native library registry, and ELF64/AArch64
//! PT_LOAD factor extraction (Audit A08/A09 compliant).
//!
//! Everything is processed in memory; nothing is extracted to disk, no archive path is ever used
//! as a filesystem path, and no Android code is executed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use flate2::Crc;
use flate2::read::DeflateDecoder;
use ring::signature::{
    ECDSA_P256_SHA256_ASN1, ECDSA_P384_SHA384_ASN1, RSA_PKCS1_2048_8192_SHA256,
    RSA_PKCS1_2048_8192_SHA512, RSA_PSS_2048_8192_SHA256, RSA_PSS_2048_8192_SHA512,
    UnparsedPublicKey,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use subtle::ConstantTimeEq;
use x783_core::dpapi::FACTOR_LEN;
use zeroize::Zeroizing;

use crate::compatibility::{
    self, COMPANION_MEMBER, FACTOR_VA, IMPLEMENTATIONS, Implementation, LIBRARY_MEMBER,
    SIGNER_DIRECT, SIGNER_PLAY, sha256_hex,
};
use crate::error::{OnboardingError, ReviewIdentity};

pub const REVIEWED_PACKAGES: &[&str] = &["com.ugreen.aiot.connect", "com.ugreen.iot.connect"];

pub const MAX_APK: usize = 256 * 1024 * 1024;
pub const MAX_BUNDLE: usize = 512 * 1024 * 1024;
pub const MAX_NESTED_APK: usize = 192 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 20_000;
pub const MAX_NESTED: usize = 64;
pub const MAX_MANIFEST: usize = 4 * 1024 * 1024;
pub const MAX_STRING_POOL_STRINGS: usize = 65_536;
pub const MAX_STRING_POOL_CHARS: usize = 2 * 1024 * 1024;
pub const MAX_LIBRARY: usize = 16 * 1024 * 1024;
pub const V2_CHUNK: usize = 1024 * 1024;
pub const V2_BLOCK_ID: u32 = 0x7109_871A;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestIdentity {
    pub package: String,
    pub version_code: Option<i64>,
    pub version_name: String,
    pub split: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageProvenance {
    pub package: String,
    pub version_name: String,
    pub version_code: Option<i64>,
    pub signer_sha256: String,
    pub channel: String,
    pub apk_sha256: String,
    pub container: String,
    pub library_sha256: String,
    pub companion_sha256: String,
    pub implementation: String,
    pub extraction: String,
}

pub struct PackageReview {
    pub package: String,
    pub version_name: String,
    pub version_code: Option<i64>,
    pub signer_sha256: String,
    pub channel: String,
    pub apk_sha256: String,
    pub container: String,
    pub library_sha256: String,
    pub companion_sha256: String,
    pub profile: String,
    pub extraction: String,
    pub factor: Option<Zeroizing<[u8; FACTOR_LEN]>>,
}

impl std::fmt::Debug for PackageReview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PackageReview")
            .field("package", &self.package)
            .field("version_name", &self.version_name)
            .field("version_code", &self.version_code)
            .field("channel", &self.channel)
            .field("profile", &self.profile)
            .finish()
    }
}

impl PackageReview {
    pub fn provenance(&self) -> PackageProvenance {
        PackageProvenance {
            package: self.package.clone(),
            version_name: self.version_name.clone(),
            version_code: self.version_code,
            signer_sha256: self.signer_sha256.clone(),
            channel: self.channel.clone(),
            apk_sha256: self.apk_sha256.clone(),
            container: self.container.clone(),
            library_sha256: self.library_sha256.clone(),
            companion_sha256: self.companion_sha256.clone(),
            implementation: self.profile.clone(),
            extraction: self.extraction.clone(),
        }
    }
}

/// Configurable policy (production uses defaults; tests may inject synthetic signers/implementations).
pub struct ReviewPolicy<'a> {
    pub signers: BTreeMap<String, String>,
    pub implementations: &'a [Implementation],
}

impl<'a> ReviewPolicy<'a> {
    pub fn reviewed_all() -> Self {
        let mut signers = BTreeMap::new();
        signers.insert(SIGNER_PLAY.to_string(), "Google Play".to_string());
        signers.insert(SIGNER_DIRECT.to_string(), "UGREEN download".to_string());
        Self {
            signers,
            implementations: IMPLEMENTATIONS,
        }
    }

    pub fn direct_download_only() -> Self {
        let mut signers = BTreeMap::new();
        signers.insert(SIGNER_DIRECT.to_string(), "UGREEN download".to_string());
        Self {
            signers,
            implementations: IMPLEMENTATIONS,
        }
    }
}

// ----------------------------------------------------------------------------- Bounded ZIP reader
#[derive(Debug, Clone)]
pub struct ZipEntry {
    pub name: String,
    pub flag_bits: u16,
    pub compression_method: u16,
    pub crc32: u32,
    pub compressed_size: usize,
    pub uncompressed_size: usize,
    pub local_header_offset: usize,
}

pub struct BoundedZip<'a> {
    data: &'a [u8],
    pub entries: Vec<ZipEntry>,
}

fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let slice = buf.get(off..off + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let slice = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    let slice = buf.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn find_eocd(data: &[u8]) -> Option<usize> {
    if data.len() < 22 {
        return None;
    }
    let min_pos = data.len().saturating_sub(22 + 0xFFFF);
    let mut pos = data.len() - 22;
    loop {
        if &data[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = read_u16_le(data, pos + 20)? as usize;
            if pos + 22 + comment_len == data.len() {
                return Some(pos);
            }
        }
        if pos == min_pos {
            return None;
        }
        pos -= 1;
    }
}

impl<'a> BoundedZip<'a> {
    pub fn open(data: &'a [u8]) -> Result<Self, OnboardingError> {
        let err = || OnboardingError::package("package_unreadable", "", None);
        let eocd = find_eocd(data).ok_or_else(err)?;
        let disk_num = read_u16_le(data, eocd + 4).ok_or_else(err)?;
        let cd_disk = read_u16_le(data, eocd + 6).ok_or_else(err)?;
        let entries_total = read_u16_le(data, eocd + 10).ok_or_else(err)? as usize;
        let cd_size = read_u32_le(data, eocd + 12).ok_or_else(err)? as usize;
        let cd_offset = read_u32_le(data, eocd + 16).ok_or_else(err)? as usize;
        if disk_num != 0 || cd_disk != 0 || entries_total > MAX_ENTRIES {
            return Err(err());
        }
        let cd_end = cd_offset.checked_add(cd_size).ok_or_else(err)?;
        if cd_end > eocd {
            return Err(err());
        }

        let mut entries = Vec::with_capacity(entries_total.min(2048));
        let mut cursor = cd_offset;
        while cursor < cd_end {
            if entries.len() >= MAX_ENTRIES {
                return Err(err());
            }
            if data.get(cursor..cursor + 4) != Some(b"PK\x01\x02") {
                return Err(err());
            }
            let flag_bits = read_u16_le(data, cursor + 8).ok_or_else(err)?;
            let compression_method = read_u16_le(data, cursor + 10).ok_or_else(err)?;
            let crc32 = read_u32_le(data, cursor + 16).ok_or_else(err)?;
            let compressed_size = read_u32_le(data, cursor + 20).ok_or_else(err)? as usize;
            let uncompressed_size = read_u32_le(data, cursor + 24).ok_or_else(err)? as usize;
            let name_len = read_u16_le(data, cursor + 28).ok_or_else(err)? as usize;
            let extra_len = read_u16_le(data, cursor + 30).ok_or_else(err)? as usize;
            let comment_len = read_u16_le(data, cursor + 32).ok_or_else(err)? as usize;
            let local_header_offset = read_u32_le(data, cursor + 42).ok_or_else(err)? as usize;

            let name_start = cursor + 46;
            let name_end = name_start.checked_add(name_len).ok_or_else(err)?;
            let next_cursor = name_end
                .checked_add(extra_len)
                .and_then(|v| v.checked_add(comment_len))
                .ok_or_else(err)?;
            if next_cursor > cd_end {
                return Err(err());
            }
            let name_bytes = &data[name_start..name_end];
            let name = String::from_utf8_lossy(name_bytes).into_owned();
            entries.push(ZipEntry {
                name,
                flag_bits,
                compression_method,
                crc32,
                compressed_size,
                uncompressed_size,
                local_header_offset,
            });
            cursor = next_cursor;
        }
        if entries.len() > MAX_ENTRIES {
            return Err(err());
        }
        for unique in [LIBRARY_MEMBER, "AndroidManifest.xml", COMPANION_MEMBER] {
            if entries.iter().filter(|e| e.name == unique).count() > 1 {
                return Err(err());
            }
        }
        Ok(Self { data, entries })
    }

    pub fn has(&self, name: &str) -> bool {
        self.entries.iter().any(|e| e.name == name)
    }

    pub fn read_bounded(&self, name: &str, limit: usize) -> Result<Vec<u8>, OnboardingError> {
        let err = || OnboardingError::package("package_unreadable", "", None);
        let entry = self.entries.iter().find(|e| e.name == name).ok_or_else(err)?;
        self.read_entry_bounded(entry, limit)
    }

    /// Stream-bounded member read (A08): refuses encrypted members, stops decompression at `limit + 1`
    /// even if header `uncompressed_size` lied, and checks exact uncompressed size + CRC-32.
    pub fn read_entry_bounded(
        &self,
        entry: &ZipEntry,
        limit: usize,
    ) -> Result<Vec<u8>, OnboardingError> {
        let err = || OnboardingError::package("package_unreadable", "", None);
        if entry.uncompressed_size > limit || (entry.flag_bits & 0x1) != 0 {
            return Err(err());
        }
        let lfh = entry.local_header_offset;
        if self.data.get(lfh..lfh + 4) != Some(b"PK\x03\x04") {
            return Err(err());
        }
        let local_flags = read_u16_le(self.data, lfh + 6).ok_or_else(err)?;
        if (local_flags & 0x1) != 0 {
            return Err(err());
        }
        let local_name_len = read_u16_le(self.data, lfh + 26).ok_or_else(err)? as usize;
        let local_extra_len = read_u16_le(self.data, lfh + 28).ok_or_else(err)? as usize;
        let payload_start = lfh
            .checked_add(30)
            .and_then(|v| v.checked_add(local_name_len))
            .and_then(|v| v.checked_add(local_extra_len))
            .ok_or_else(err)?;
        let payload_end = payload_start
            .checked_add(entry.compressed_size)
            .ok_or_else(err)?;
        let compressed = self.data.get(payload_start..payload_end).ok_or_else(err)?;

        let out = match entry.compression_method {
            0 => {
                if compressed.len() != entry.uncompressed_size || compressed.len() > limit {
                    return Err(err());
                }
                compressed.to_vec()
            }
            8 => {
                let mut decoder = DeflateDecoder::new(compressed).take((limit + 1) as u64);
                let mut buf = Vec::with_capacity(entry.uncompressed_size.min(65_536));
                decoder.read_to_end(&mut buf).map_err(|_| err())?;
                if buf.len() > limit || buf.len() != entry.uncompressed_size {
                    return Err(err());
                }
                buf
            }
            _ => return Err(err()),
        };

        let mut crc = Crc::new();
        crc.update(&out);
        if crc.sum() != entry.crc32 {
            return Err(err());
        }
        Ok(out)
    }
}

// ----------------------------------------------------------------------------- Compiled AXML manifest (A08)
/// Parse an AXML string pool with offset deduplication & character/count budgets (Audit A08).
pub fn parse_axml_string_pool(chunk: &[u8]) -> Result<Vec<Arc<str>>, OnboardingError> {
    let err = || OnboardingError::package("package_unreadable", "", None);
    if chunk.len() < 28 {
        return Err(err());
    }
    let header = read_u16_le(chunk, 2).ok_or_else(err)? as usize;
    let count = read_u32_le(chunk, 8).ok_or_else(err)? as usize;
    let flags = read_u32_le(chunk, 16).ok_or_else(err)?;
    let start = read_u32_le(chunk, 20).ok_or_else(err)? as usize;
    if count > MAX_STRING_POOL_STRINGS
        || header < 28
        || header.checked_add(count.saturating_mul(4)).is_none_or(|e| e > chunk.len())
        || start > chunk.len()
    {
        return Err(err());
    }
    let is_utf8 = (flags & 0x100) != 0;
    let mut out: Vec<Arc<str>> = Vec::with_capacity(count);
    let mut cache: HashMap<u32, Arc<str>> = HashMap::new();
    let mut decoded_chars = 0usize;

    for i in 0..count {
        let rel = read_u32_le(chunk, header + 4 * i).ok_or_else(err)?;
        if let Some(cached) = cache.get(&rel) {
            out.push(cached.clone());
            continue;
        }
        let mut o = start.checked_add(rel as usize).ok_or_else(err)?;
        if o >= chunk.len() {
            return Err(err());
        }
        let text: String = if is_utf8 {
            let char_len_b = *chunk.get(o).ok_or_else(err)?;
            o = o
                .checked_add(if (char_len_b & 0x80) != 0 { 2 } else { 1 })
                .ok_or_else(err)?;
            let byte_len_b = *chunk.get(o).ok_or_else(err)?;
            let n: usize = if (byte_len_b & 0x80) != 0 {
                let lo = *chunk.get(o + 1).ok_or_else(err)?;
                o += 2;
                (((byte_len_b & 0x7F) as usize) << 8) | (lo as usize)
            } else {
                o += 1;
                byte_len_b as usize
            };
            let end = o.checked_add(n).ok_or_else(err)?;
            let bytes = chunk.get(o..end).ok_or_else(err)?;
            String::from_utf8_lossy(bytes).into_owned()
        } else {
            let mut n = read_u16_le(chunk, o).ok_or_else(err)? as usize;
            o += 2;
            if (n & 0x8000) != 0 {
                let lo = read_u16_le(chunk, o).ok_or_else(err)? as usize;
                o += 2;
                n = ((n & 0x7FFF) << 16) | lo;
            }
            let byte_len = n.checked_mul(2).ok_or_else(err)?;
            let end = o.checked_add(byte_len).ok_or_else(err)?;
            let raw = chunk.get(o..end).ok_or_else(err)?;
            let units: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16_lossy(&units)
        };
        decoded_chars = decoded_chars.saturating_add(text.chars().count());
        if decoded_chars > MAX_STRING_POOL_CHARS {
            return Err(err());
        }
        let shared: Arc<str> = Arc::from(text);
        cache.insert(rel, shared.clone());
        out.push(shared);
    }
    Ok(out)
}

/// Extract `package`, `versionCode`, `versionName`, and `split` from compiled `AndroidManifest.xml`.
pub fn manifest_identity(manifest: &[u8]) -> Result<ManifestIdentity, OnboardingError> {
    let err = || OnboardingError::package("package_unreadable", "", None);
    if read_u16_le(manifest, 0) != Some(0x0003) {
        return Err(err());
    }
    let mut strings: Vec<Arc<str>> = Vec::new();
    let mut ids: Vec<u32> = Vec::new();
    let mut o = 8usize;
    while o + 8 <= manifest.len() {
        let kind = read_u16_le(manifest, o).ok_or_else(err)?;
        let header = read_u16_le(manifest, o + 2).ok_or_else(err)? as usize;
        let size = read_u32_le(manifest, o + 4).ok_or_else(err)? as usize;
        if size < 8 || o.checked_add(size).is_none_or(|end| end > manifest.len()) {
            return Err(err());
        }
        if kind == 0x0001 {
            strings = parse_axml_string_pool(&manifest[o..o + size])?;
        } else if kind == 0x0180 {
            let count = (size - 8) / 4;
            ids.clear();
            ids.reserve(count);
            for i in 0..count {
                ids.push(read_u32_le(manifest, o + 8 + i * 4).ok_or_else(err)?);
            }
        } else if kind == 0x0102 {
            let ext = o.checked_add(header).ok_or_else(err)?;
            let name_idx = read_u32_le(manifest, ext + 4).ok_or_else(err)? as usize;
            let attr_start = read_u16_le(manifest, ext + 8).ok_or_else(err)? as usize;
            let attr_size = read_u16_le(manifest, ext + 10).ok_or_else(err)? as usize;
            let attr_count = read_u16_le(manifest, ext + 12).ok_or_else(err)? as usize;
            if strings.get(name_idx).map(AsRef::as_ref) != Some("manifest") {
                return Err(err());
            }
            let mut found: HashMap<String, String> = HashMap::new();
            for i in 0..attr_count {
                let a = ext
                    .checked_add(attr_start)
                    .and_then(|v| v.checked_add(i.checked_mul(attr_size)?))
                    .ok_or_else(err)?;
                if a + 20 > manifest.len() {
                    return Err(err());
                }
                let aname = read_u32_le(manifest, a + 4).ok_or_else(err)? as usize;
                let raw = read_u32_le(manifest, a + 8).ok_or_else(err)?;
                let vtype = *manifest.get(a + 15).ok_or_else(err)?;
                let vdata = read_u32_le(manifest, a + 16).ok_or_else(err)?;
                let mut key = strings
                    .get(aname)
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                if let Some(&rid) = ids.get(aname) {
                    match rid {
                        0x0101_021B => key = "versionCode".to_string(),
                        0x0101_021C => key = "versionName".to_string(),
                        _ => {}
                    }
                }
                if raw != 0xFFFF_FFFF
                    && let Some(s) = strings.get(raw as usize)
                {
                    found.insert(key, s.to_string());
                } else if vtype == 0x10 || vtype == 0x11 {
                    found.insert(key, vdata.to_string());
                } else if vtype == 0x03
                    && let Some(s) = strings.get(vdata as usize)
                {
                    found.insert(key, s.to_string());
                }
            }
            let version_code = found
                .get("versionCode")
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<i64>().ok());
            return Ok(ManifestIdentity {
                package: found.get("package").cloned().unwrap_or_default(),
                version_code,
                version_name: found.get("versionName").cloned().unwrap_or_default(),
                split: found.get("split").cloned().unwrap_or_default(),
            });
        }
        o += size;
    }
    Err(err())
}

// ----------------------------------------------------------------------------- Minimal ASN.1 DER for X.509 SPKI
struct DerTlv<'a> {
    tag: u8,
    full: &'a [u8],
    value: &'a [u8],
    rest: &'a [u8],
}

fn read_der_tlv(input: &[u8]) -> Option<DerTlv<'_>> {
    let tag = *input.first()?;
    let len_byte = *input.get(1)?;
    let (len, header_len) = if (len_byte & 0x80) == 0 {
        (len_byte as usize, 2usize)
    } else {
        let count = (len_byte & 0x7F) as usize;
        if count == 0 || count > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..count {
            let b = *input.get(2 + i)?;
            // Reject non-minimal leading zero in DER length
            if i == 0 && b == 0 {
                return None;
            }
            len = (len << 8) | (b as usize);
        }
        if len < 128 {
            return None;
        }
        (len, 2 + count)
    };
    let end = header_len.checked_add(len)?;
    if end > input.len() {
        return None;
    }
    Some(DerTlv {
        tag,
        full: &input[..end],
        value: &input[header_len..end],
        rest: &input[end..],
    })
}

/// Extract exact SubjectPublicKeyInfo DER bytes from an X.509 DER certificate.
fn extract_x509_spki(cert_der: &[u8]) -> Option<&[u8]> {
    let cert = read_der_tlv(cert_der)?;
    if cert.tag != 0x30 || !cert.rest.is_empty() {
        return None;
    }
    let tbs = read_der_tlv(cert.value)?;
    if tbs.tag != 0x30 {
        return None;
    }
    let mut cur = tbs.value;
    // Optional [0] EXPLICIT version
    if cur.first() == Some(&0xA0) {
        let ver = read_der_tlv(cur)?;
        cur = ver.rest;
    }
    // serialNumber (INTEGER), signature (SEQUENCE), issuer (SEQUENCE), validity (SEQUENCE), subject (SEQUENCE)
    for expected_tag in [0x02u8, 0x30, 0x30, 0x30, 0x30] {
        let field = read_der_tlv(cur)?;
        if field.tag != expected_tag {
            return None;
        }
        cur = field.rest;
    }
    let spki = read_der_tlv(cur)?;
    if spki.tag != 0x30 {
        return None;
    }
    Some(spki.full)
}

struct ParsedSpki<'a> {
    oid: &'a [u8],
    curve_oid: Option<&'a [u8]>,
    key_bytes: &'a [u8],
}

/// Parse SubjectPublicKeyInfo DER -> algorithm OID, optional curve OID, and key BIT STRING payload.
fn parse_spki(spki_der: &[u8]) -> Option<ParsedSpki<'_>> {
    let seq = read_der_tlv(spki_der)?;
    if seq.tag != 0x30 || !seq.rest.is_empty() {
        return None;
    }
    let alg_id = read_der_tlv(seq.value)?;
    if alg_id.tag != 0x30 {
        return None;
    }
    let oid = read_der_tlv(alg_id.value)?;
    if oid.tag != 0x06 {
        return None;
    }
    let param_oid = if !oid.rest.is_empty() {
        let p = read_der_tlv(oid.rest)?;
        if p.tag == 0x06 { Some(p.value) } else { None }
    } else {
        None
    };
    let bit_str = read_der_tlv(alg_id.rest)?;
    if bit_str.tag != 0x03 || !bit_str.rest.is_empty() || bit_str.value.is_empty() {
        return None;
    }
    // Unused bits byte must be 0
    if bit_str.value[0] != 0 {
        return None;
    }
    Some(ParsedSpki {
        oid: oid.value,
        curve_oid: param_oid,
        key_bytes: &bit_str.value[1..],
    })
}

// OIDs (value bytes without tag/len)
const OID_RSA_ENCRYPTION: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
const OID_SECP256R1: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
const OID_SECP384R1: &[u8] = &[0x2B, 0x81, 0x04, 0x00, 0x22];

// ----------------------------------------------------------------------------- APK Signature Scheme v2
fn lp_slice(buf: &[u8], off: usize) -> Option<(&[u8], usize)> {
    let n = read_u32_le(buf, off)? as usize;
    let start = off.checked_add(4)?;
    let end = start.checked_add(n)?;
    Some((buf.get(start..end)?, end))
}

fn lp_seq(buf: &[u8]) -> Option<Vec<&[u8]>> {
    let mut items = Vec::new();
    let mut o = 0usize;
    while o < buf.len() {
        let (item, next) = lp_slice(buf, o)?;
        items.push(item);
        o = next;
    }
    Some(items)
}

fn alg_uses_sha512(alg: u32) -> Option<bool> {
    match alg {
        0x0101 | 0x0103 | 0x0201 => Some(false),
        0x0102 | 0x0104 | 0x0202 => Some(true),
        _ => None,
    }
}

fn verify_v2_sig(
    alg: u32,
    spki_der: &[u8],
    signature: &[u8],
    signed: &[u8],
) -> Result<(), OnboardingError> {
    let err = || OnboardingError::package("package_signature_invalid", "", None);
    let spki = parse_spki(spki_der).ok_or_else(err)?;
    let (oid, curve_oid, key_bytes) = (spki.oid, spki.curve_oid, spki.key_bytes);
    match alg {
        0x0101 if oid == OID_RSA_ENCRYPTION => {
            UnparsedPublicKey::new(&RSA_PSS_2048_8192_SHA256, key_bytes)
                .verify(signed, signature)
                .map_err(|_| err())
        }
        0x0102 if oid == OID_RSA_ENCRYPTION => {
            UnparsedPublicKey::new(&RSA_PSS_2048_8192_SHA512, key_bytes)
                .verify(signed, signature)
                .map_err(|_| err())
        }
        0x0103 if oid == OID_RSA_ENCRYPTION => {
            UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key_bytes)
                .verify(signed, signature)
                .map_err(|_| err())
        }
        0x0104 if oid == OID_RSA_ENCRYPTION => {
            UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA512, key_bytes)
                .verify(signed, signature)
                .map_err(|_| err())
        }
        0x0201 if oid == OID_EC_PUBLIC_KEY && curve_oid == Some(OID_SECP256R1) => {
            UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, key_bytes)
                .verify(signed, signature)
                .map_err(|_| err())
        }
        0x0202 if oid == OID_EC_PUBLIC_KEY && curve_oid == Some(OID_SECP384R1) => {
            UnparsedPublicKey::new(&ECDSA_P384_SHA384_ASN1, key_bytes)
                .verify(signed, signature)
                .map_err(|_| err())
        }
        _ => Err(err()),
    }
}

pub fn content_digest(sections: &[&[u8]], use_sha512: bool) -> Vec<u8> {
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    for section in sections {
        for part in section.chunks(V2_CHUNK) {
            if use_sha512 {
                let mut h = Sha512::new();
                h.update([0xA5]);
                h.update((part.len() as u32).to_le_bytes());
                h.update(part);
                chunks.push(h.finalize().to_vec());
            } else {
                let mut h = Sha256::new();
                h.update([0xA5]);
                h.update((part.len() as u32).to_le_bytes());
                h.update(part);
                chunks.push(h.finalize().to_vec());
            }
        }
    }
    if use_sha512 {
        let mut top = Sha512::new();
        top.update([0x5A]);
        top.update((chunks.len() as u32).to_le_bytes());
        for c in &chunks {
            top.update(c);
        }
        top.finalize().to_vec()
    } else {
        let mut top = Sha256::new();
        top.update([0x5A]);
        top.update((chunks.len() as u32).to_le_bytes());
        for c in &chunks {
            top.update(c);
        }
        top.finalize().to_vec()
    }
}

/// Verify APK Signature Scheme v2 over the full APK bytes. Returns the signer certificate's SHA-256 hex.
///
/// Requires exactly one signer, SPKI match with first certificate, every listed signature verified,
/// exact signature/digest algorithm set match, and verified 1 MiB chunked content digests.
pub fn verify_apk_v2(apk: &[u8]) -> Result<String, OnboardingError> {
    let err = || OnboardingError::package("package_signature_invalid", "", None);
    let eocd = find_eocd(apk).ok_or_else(err)?;
    let cd_size = read_u32_le(apk, eocd + 12).ok_or_else(err)? as usize;
    let cd_offset = read_u32_le(apk, eocd + 16).ok_or_else(err)? as usize;
    if cd_offset.checked_add(cd_size) != Some(eocd) || cd_offset < 32 {
        return Err(err());
    }
    if apk.get(cd_offset - 16..cd_offset) != Some(b"APK Sig Block 42") {
        return Err(err());
    }
    let block_size = read_u64_le(apk, cd_offset - 24).ok_or_else(err)? as usize;
    if block_size < 24 || block_size + 8 > cd_offset {
        return Err(err());
    }
    let start = cd_offset - block_size - 8;
    if read_u64_le(apk, start) != Some(block_size as u64) {
        return Err(err());
    }

    let pairs = &apk[start + 8..cd_offset - 24];
    let mut o = 0usize;
    let mut v2: Option<&[u8]> = None;
    while o < pairs.len() {
        let len = read_u64_le(pairs, o).ok_or_else(err)? as usize;
        if len < 4 || o.checked_add(8).and_then(|v| v.checked_add(len)).is_none_or(|e| e > pairs.len()) {
            return Err(err());
        }
        let id = read_u32_le(pairs, o + 8).ok_or_else(err)?;
        if id == V2_BLOCK_ID {
            if v2.is_some() {
                return Err(err());
            }
            v2 = Some(&pairs[o + 12..o + 8 + len]);
        }
        o += 8 + len;
    }
    let v2 = v2.ok_or_else(err)?;
    let (signers_buf, _) = lp_slice(v2, 0).ok_or_else(err)?;
    let signers = lp_seq(signers_buf).ok_or_else(err)?;
    if signers.len() != 1 {
        return Err(err());
    }
    let (signed, p1) = lp_slice(signers[0], 0).ok_or_else(err)?;
    let (signatures_buf, p2) = lp_slice(signers[0], p1).ok_or_else(err)?;
    let (public_der, _) = lp_slice(signers[0], p2).ok_or_else(err)?;

    let (digests_buf, s1) = lp_slice(signed, 0).ok_or_else(err)?;
    let (certs_buf, _) = lp_slice(signed, s1).ok_or_else(err)?;
    let certs = lp_seq(certs_buf).ok_or_else(err)?;
    if certs.is_empty() {
        return Err(err());
    }
    let cert_spki = extract_x509_spki(certs[0]).ok_or_else(err)?;
    if cert_spki.len() != public_der.len() || !bool::from(cert_spki.ct_eq(public_der)) {
        return Err(err());
    }

    let mut sigs: BTreeMap<u32, &[u8]> = BTreeMap::new();
    for item in lp_seq(signatures_buf).ok_or_else(err)? {
        let alg = read_u32_le(item, 0).ok_or_else(err)?;
        let (sig, _) = lp_slice(item, 4).ok_or_else(err)?;
        sigs.insert(alg, sig);
    }
    let mut digests: BTreeMap<u32, &[u8]> = BTreeMap::new();
    for item in lp_seq(digests_buf).ok_or_else(err)? {
        let alg = read_u32_le(item, 0).ok_or_else(err)?;
        let (dig, _) = lp_slice(item, 4).ok_or_else(err)?;
        digests.insert(alg, dig);
    }
    let supported: Vec<u32> = sigs
        .keys()
        .copied()
        .filter(|&a| alg_uses_sha512(a).is_some())
        .collect();
    if supported.is_empty() || sigs.keys().collect::<HashSet<_>>() != digests.keys().collect::<HashSet<_>>() {
        return Err(err());
    }
    for &alg in &supported {
        verify_v2_sig(alg, public_der, sigs[&alg], signed)?;
    }

    let mut eocd_copy = apk[eocd..].to_vec();
    let start_u32 = u32::try_from(start).map_err(|_| err())?;
    eocd_copy[16..20].copy_from_slice(&start_u32.to_le_bytes());
    let sections: [&[u8]; 3] = [&apk[..start], &apk[cd_offset..eocd], &eocd_copy];
    for &alg in &supported {
        let use_sha512 = alg_uses_sha512(alg).ok_or_else(err)?;
        let expected = content_digest(&sections, use_sha512);
        let actual = digests[&alg];
        if expected.len() != actual.len() || !bool::from(expected.as_slice().ct_eq(actual)) {
            return Err(err());
        }
    }

    Ok(sha256_hex(certs[0]))
}

// ----------------------------------------------------------------------------- ELF64/AArch64 PT_LOAD extraction
/// Extract the 16-byte factor at the reviewed `factor_va` through a unique read-only `PT_LOAD`
/// segment. Never uses VA directly as a file offset; fails closed on any unexpected ELF layout.
pub fn extract_elf_factor_at(
    library: &[u8],
    factor_va: u64,
) -> Result<Zeroizing<[u8; FACTOR_LEN]>, OnboardingError> {
    let err = || OnboardingError::crypto("unsupported_factor_artifact_layout");
    if library.len() < 64 || &library[..6] != b"\x7fELF\x02\x01" {
        return Err(err());
    }
    let e_machine = read_u16_le(library, 18).ok_or_else(err)?;
    if e_machine != 183 {
        // EM_AARCH64
        return Err(err());
    }
    let phoff = read_u64_le(library, 32).ok_or_else(err)? as usize;
    let entry_size = read_u16_le(library, 54).ok_or_else(err)? as usize;
    let count = read_u16_le(library, 56).ok_or_else(err)? as usize;
    if entry_size != 56 || !(1..=64).contains(&count) {
        return Err(err());
    }
    let ph_end = phoff
        .checked_add(count.checked_mul(56).ok_or_else(err)?)
        .ok_or_else(err)?;
    if ph_end > library.len() {
        return Err(err());
    }

    let mut matches: Vec<&[u8]> = Vec::new();
    for i in 0..count {
        let off = phoff + i * 56;
        let kind = read_u32_le(library, off).ok_or_else(err)?;
        let flags = read_u32_le(library, off + 4).ok_or_else(err)?;
        let p_offset = read_u64_le(library, off + 8).ok_or_else(err)?;
        let p_vaddr = read_u64_le(library, off + 16).ok_or_else(err)?;
        let p_filesz = read_u64_le(library, off + 32).ok_or_else(err)?;
        let p_memsz = read_u64_le(library, off + 40).ok_or_else(err)?;
        let va_end = p_vaddr.checked_add(p_filesz).ok_or_else(err)?;
        if kind == 1 && p_vaddr <= factor_va && factor_va + 16 <= va_end {
            // Require read-only (PF_R = 4, PF_W = 2 clear)
            if (flags & 2) != 0
                || (flags & 4) == 0
                || p_filesz > p_memsz
                || p_offset.checked_add(p_filesz).is_none_or(|e| e > library.len() as u64)
            {
                return Err(err());
            }
            let pos = (p_offset + (factor_va - p_vaddr)) as usize;
            matches.push(library.get(pos..pos + 16).ok_or_else(err)?);
        }
    }
    if matches.len() != 1 || matches[0].len() != FACTOR_LEN {
        return Err(err());
    }
    let mut out = [0u8; FACTOR_LEN];
    out.copy_from_slice(matches[0]);
    Ok(Zeroizing::new(out))
}

/// Extract the 16-byte factor at the `zc-arm64-v1` VA (`0x8B0`).
pub fn extract_elf_factor(library: &[u8]) -> Result<Zeroizing<[u8; FACTOR_LEN]>, OnboardingError> {
    extract_elf_factor_at(library, FACTOR_VA)
}

// ----------------------------------------------------------------------------- Package review entrypoint
fn read_manifest_from_zip(archive: &BoundedZip<'_>) -> Result<ManifestIdentity, OnboardingError> {
    if !archive.has("AndroidManifest.xml") {
        return Err(OnboardingError::package("package_unreadable", "", None));
    }
    let raw = archive.read_bounded("AndroidManifest.xml", MAX_MANIFEST)?;
    manifest_identity(&raw)
}

enum LocatedApk {
    Found {
        apk_bytes: Vec<u8>,
        ident: ManifestIdentity,
        library: Vec<u8>,
        companion: Option<Vec<u8>>,
        container: &'static str,
    },
    MissingLibrary {
        ident: ManifestIdentity,
    },
}

fn locate_target_apk(data: &[u8]) -> Result<LocatedApk, OnboardingError> {
    let outer = BoundedZip::open(data)?;
    if outer.has(LIBRARY_MEMBER) {
        let ident = read_manifest_from_zip(&outer)?;
        let library = outer.read_bounded(LIBRARY_MEMBER, MAX_LIBRARY)?;
        let companion = if outer.has(COMPANION_MEMBER) {
            Some(outer.read_bounded(COMPANION_MEMBER, MAX_LIBRARY)?)
        } else {
            None
        };
        return Ok(LocatedApk::Found {
            apk_bytes: data.to_vec(),
            ident,
            library,
            companion,
            container: "apk",
        });
    }
    if outer.has("AndroidManifest.xml") {
        let ident = read_manifest_from_zip(&outer)?;
        return Ok(LocatedApk::MissingLibrary { ident });
    }

    // Split APK bundle (.apks/.xapk/.apkm/.zip)
    let mut inner: Vec<&ZipEntry> = outer
        .entries
        .iter()
        .filter(|e| e.name.to_ascii_lowercase().ends_with(".apk"))
        .collect();
    if inner.is_empty() || inner.len() > MAX_NESTED {
        return Err(OnboardingError::package("package_unreadable", "", None));
    }
    let unique_names: HashSet<&str> = inner.iter().map(|e| e.name.as_str()).collect();
    if unique_names.len() != inner.len() {
        return Err(OnboardingError::package("package_unreadable", "", None));
    }
    // Check ARM64 splits first
    inner.sort_by_key(|e| !e.name.to_ascii_lowercase().contains("arm64"));

    let mut base_ident: Option<ManifestIdentity> = None;
    let mut decompressed = 0usize;
    for entry in inner {
        let remaining = MAX_BUNDLE.saturating_sub(decompressed);
        if remaining == 0 {
            return Err(OnboardingError::package("package_unreadable", "", None));
        }
        let nested_bytes = outer.read_entry_bounded(entry, MAX_NESTED_APK.min(remaining))?;
        decompressed += nested_bytes.len();
        let nested = BoundedZip::open(&nested_bytes)?;
        if nested.has(LIBRARY_MEMBER) {
            let ident = read_manifest_from_zip(&nested)?;
            let library = nested.read_bounded(LIBRARY_MEMBER, MAX_LIBRARY)?;
            let companion = if nested.has(COMPANION_MEMBER) {
                Some(nested.read_bounded(COMPANION_MEMBER, MAX_LIBRARY)?)
            } else {
                None
            };
            return Ok(LocatedApk::Found {
                apk_bytes: nested_bytes,
                ident,
                library,
                companion,
                container: "bundle",
            });
        }
        if base_ident.is_none() && nested.has("AndroidManifest.xml") {
            let id = read_manifest_from_zip(&nested)?;
            if id.split.is_empty() {
                base_ident = Some(id);
            }
        }
    }
    let ident = base_ident.ok_or_else(|| OnboardingError::package("package_unreadable", "", None))?;
    Ok(LocatedApk::MissingLibrary { ident })
}

pub fn review_package_bytes_with_policy(
    data: &[u8],
    policy: &ReviewPolicy<'_>,
) -> Result<PackageReview, OnboardingError> {
    if data.is_empty() || data.len() > MAX_BUNDLE {
        return Err(OnboardingError::package("package_unreadable", "", None));
    }
    let located = locate_target_apk(data)?;
    let (apk_bytes, ident, library, companion, container) = match located {
        LocatedApk::MissingLibrary { ident } => {
            if !REVIEWED_PACKAGES.contains(&ident.package.as_str()) {
                return Err(OnboardingError::package(
                    "package_wrong_application",
                    &ident.package,
                    None,
                ));
            }
            return Err(OnboardingError::package(
                "factor_library_not_in_package",
                &ident.version_name,
                None,
            ));
        }
        LocatedApk::Found {
            apk_bytes,
            ident,
            library,
            companion,
            container,
        } => (apk_bytes, ident, library, companion, container),
    };

    if !REVIEWED_PACKAGES.contains(&ident.package.as_str()) {
        return Err(OnboardingError::package(
            "package_wrong_application",
            &ident.package,
            None,
        ));
    }
    if apk_bytes.len() > MAX_APK {
        return Err(OnboardingError::package("package_unreadable", "", None));
    }
    let signer = verify_apk_v2(&apk_bytes)?;
    let channel = policy
        .signers
        .get(&signer)
        .ok_or_else(|| {
            OnboardingError::package("package_signer_not_reviewed", &ident.version_name, None)
        })?
        .clone();

    let apk_sha256 = sha256_hex(&apk_bytes);
    let impl_entry =
        compatibility::implementation_for_list(policy.implementations, &library, companion.as_deref());
    let Some(impl_entry) = impl_entry else {
        let review = ReviewIdentity {
            package: ident.package.clone(),
            version_name: ident.version_name.clone(),
            version_code: ident.version_code,
            signer_sha256: signer,
            apk_sha256,
            library_member: LIBRARY_MEMBER.to_string(),
            library_size: library.len(),
            library_sha256: sha256_hex(&library),
            companion_member: COMPANION_MEMBER.to_string(),
            companion_size: companion.as_ref().map(Vec::len),
            companion_sha256: companion.as_deref().map(sha256_hex),
        };
        return Err(OnboardingError::package(
            "package_incompatible_build",
            &ident.version_name,
            Some(review),
        ));
    };

    let factor = extract_elf_factor_at(&library, impl_entry.factor_va).map_err(|_| {
        OnboardingError::package("package_incompatible_build", &ident.version_name, None)
    })?;

    Ok(PackageReview {
        package: ident.package,
        version_name: ident.version_name,
        version_code: ident.version_code,
        signer_sha256: signer,
        channel,
        apk_sha256,
        container: container.to_string(),
        library_sha256: impl_entry.library_sha256.to_string(),
        companion_sha256: impl_entry.companion_sha256.to_string(),
        profile: impl_entry.profile.to_string(),
        extraction: impl_entry.extraction.to_string(),
        factor: Some(factor),
    })
}

pub fn review_package_bytes(data: &[u8]) -> Result<PackageReview, OnboardingError> {
    review_package_bytes_with_policy(data, &ReviewPolicy::reviewed_all())
}

pub fn review_package_file(path: &Path) -> Result<PackageReview, OnboardingError> {
    review_package_file_with_policy(path, &ReviewPolicy::reviewed_all())
}

pub fn review_package_file_with_policy(
    path: &Path,
    policy: &ReviewPolicy<'_>,
) -> Result<PackageReview, OnboardingError> {
    let meta = fs::metadata(path)
        .map_err(|_| OnboardingError::package("package_unreadable", "", None))?;
    let size = meta.len();
    if size == 0 || size > MAX_BUNDLE as u64 {
        return Err(OnboardingError::package("package_unreadable", "", None));
    }
    let data =
        fs::read(path).map_err(|_| OnboardingError::package("package_unreadable", "", None))?;
    review_package_bytes_with_policy(&data, policy)
}
