//! Comprehensive Phase R4 `x783-onboarding` verification suite:
//! - Bit-for-bit Golden Test Vector parity against Python (`rust/golden/r4_onboarding_vectors.json`)
//! - Audit A08/A09 hostile-input parser & atomic DPAPI factor store tests
//! - Synthetic & local official APK Signature Scheme v2 + AXML + ELF64/AArch64 verification
//! - Official download redirect/MD5/expiry/cancellation/offline policy tests
//! - Full generation-6 offline provisioning simulation (duplicate EE 05, no SET0D, bind-1 nulls,
//!   exact-payload WriteScope, append-only SQLite journal, generations/recovery, late-licence 90 s
//!   + read-only Cloud completion, and Audit A01 post-COMPLETE cleanup separation).

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use flate2::Compression;
use flate2::write::DeflateEncoder;
use md5::{Digest as Md5Digest, Md5};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use x783_ble::{
    Advertisement as BleAdv, BleConnection, BleError, BleRadio, BoxFuture as BleBoxFuture,
    ScanMode, WindowsLinkStatus,
};
use x783_core::dpapi::FactorStore;
use x783_core::netpolicy;
use x783_onboarding::{
    AccountContext, BindJournal, BoxFuture, CatalogProduct, CloudTelemetry, DownloadBody, DownloadHttpResponse, DownloadOpener, EncryptedSession,
    FactorProvider, FactorStoreState, Frame, FrameStream, GatewayCredentials, GatewayReply,
    GatewayTransport, IN_RUN_COMPLETION_KIND, Implementation, LICENCE_COMPLETION_KIND,
    LICENSE_RESULT_TIMEOUT_S, MemoryFactor, NOTIFY, OnboardingError, OnboardingHttp,
    PacketAssembler, PendingCompletion, ProvisioningDir, QUERY, RECOVERY_VERIFIED_ABSENT,
    ReviewPolicy, SET, SIGNER_DIRECT, SIGNER_PLAY, SessionState, SurveyResult, TargetPin,
    TrafficCipher, USER_ID_PRODUCTS, WIFI_RESULT_TIMEOUT_S, WifiCredentials, X783_CATALOG_NAME,
    X783_PRODUCT, acquire_official, build_bind_request, check_store, crypto_self_test,
    expected_aa06_query_hex, extract_elf_factor, factor_status, friendly, generation_workflow_id,
    import_package, license_payload, lookup_rtcx_domain, open_user_confirmed_scope, packetize,
    parse_axml_string_pool, parse_identity_proof, parse_manufacturer, parse_unique_json,
    parse_wifi_list, provision_with_adapters, reconcile_proof, recover, review_package_bytes,
    review_package_bytes_with_policy, review_package_file, scan_x783, set_aside_unreadable, survey,
    target_fingerprint, unconfirmed_in_account, validate_rtcx_domain, verify_apk_v2,
    verify_completion, wifi_payload, workflow_id_for,
};
use zeroize::Zeroizing;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn load_golden() -> Value {
    let p = repo_root()
        .join("rust")
        .join("golden")
        .join("r4_onboarding_vectors.json");
    let raw = std::fs::read_to_string(&p).expect("read r4_onboarding_vectors.json");
    serde_json::from_str(&raw).expect("parse r4_onboarding_vectors.json")
}

// ----------------------------------------------------------------------------- 1. Golden Vector Parity
#[test]
fn golden_vectors_crypto_framing_payloads_identity_and_apk_v2() {
    crypto_self_test().expect("KAT self-test");
    assert!(!USER_ID_PRODUCTS.contains(&X783_PRODUCT));
    assert_eq!(WIFI_RESULT_TIMEOUT_S, 60);
    assert_eq!(LICENSE_RESULT_TIMEOUT_S, 90);

    let g = load_golden();

    // Crypto
    let factor = hex::decode(g["crypto"]["factor_hex"].as_str().unwrap()).unwrap();
    let r1 = hex::decode(g["crypto"]["r1_hex"].as_str().unwrap()).unwrap();
    let r2 = hex::decode(g["crypto"]["r2_hex"].as_str().unwrap()).unwrap();
    let mut cipher = TrafficCipher::derive(&factor, &r1, &r2).unwrap();

    let sample_pt = hex::decode(g["crypto"]["sample_pt_hex"].as_str().unwrap()).unwrap();
    let sample_ct = hex::decode(g["crypto"]["sample_ct_hex"].as_str().unwrap()).unwrap();
    assert_eq!(cipher.encrypt(&sample_pt).unwrap(), sample_ct);
    assert_eq!(cipher.decrypt(&sample_ct).unwrap(), sample_pt);

    let aligned_pt = hex::decode(g["crypto"]["aligned_pt_hex"].as_str().unwrap()).unwrap();
    let aligned_ct = hex::decode(g["crypto"]["aligned_ct_hex"].as_str().unwrap()).unwrap();
    assert_eq!(cipher.encrypt(&aligned_pt).unwrap(), aligned_ct);
    assert_eq!(cipher.decrypt(&aligned_ct).unwrap(), aligned_pt);

    // EncryptedSession handshake + wrong-factor refusal
    let provider: Arc<dyn FactorProvider> = Arc::new(MemoryFactor::new(&factor).unwrap());
    let r1_clone = r1.clone();
    let mut sess = EncryptedSession::with_rng(provider, move |_| r1_clone.clone());
    let challenge = sess.begin().unwrap();
    assert_eq!((challenge.sof, challenge.cmd, challenge.data.as_slice()), (QUERY, 0xFF, r1.as_slice()));
    let reply_raw = hex::decode(g["crypto"]["handshake_reply_hex"].as_str().unwrap()).unwrap();
    let reply = Frame::decode(&reply_raw).unwrap();
    sess.accept(&reply).unwrap();
    assert_eq!(sess.state, SessionState::Active);
    let enc = sess.encrypt(&Frame::new(QUERY, 5, sample_pt.clone())).unwrap();
    assert_eq!(enc.data, sample_ct);
    assert_eq!(sess.decrypt(&enc).unwrap().data, sample_pt);
    // cmd 0xFF forbidden after handshake
    assert_eq!(
        sess.encrypt(&Frame::new(QUERY, 0xFF, vec![0])).unwrap_err().code,
        "unexpected_session_command"
    );
    assert_eq!(sess.state, SessionState::Closed);

    // Wrong factor must fail closed
    let bad_prov: Arc<dyn FactorProvider> = Arc::new(MemoryFactor::new(&[0x99u8; 16]).unwrap());
    let r1_clone2 = r1.clone();
    let mut bad_sess = EncryptedSession::with_rng(bad_prov, move |_| r1_clone2.clone());
    let _ = bad_sess.begin().unwrap();
    assert_eq!(bad_sess.accept(&reply).unwrap_err().code, "handshake_rejected");
    assert_eq!(bad_sess.state, SessionState::Closed);

    // Packetization & FrameStream
    let large = hex::decode(g["packetization"]["large_frame_hex"].as_str().unwrap()).unwrap();
    let expected_20: Vec<String> = g["packetization"]["d0_chunks_20"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let actual_20: Vec<String> = packetize(&large, 20)
        .unwrap()
        .into_iter()
        .map(hex::encode)
        .collect();
    assert_eq!(actual_20, expected_20);

    let expected_64: Vec<String> = g["packetization"]["d0_chunks_64"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let actual_64: Vec<String> = packetize(&large, 64)
        .unwrap()
        .into_iter()
        .map(hex::encode)
        .collect();
    assert_eq!(actual_64, expected_64);

    // Roundtrip D0 reassembly + FrameStream
    let mut asm = PacketAssembler::new();
    let mut assembled = None;
    for chunk_hex in &actual_20 {
        let bytes = hex::decode(chunk_hex).unwrap();
        if let Some(full) = asm.feed(&bytes).unwrap() {
            assembled = Some(full);
        }
    }
    assert_eq!(assembled.as_deref(), Some(large.as_slice()));
    let mut fs = FrameStream::new();
    let frames = fs.feed(assembled.as_deref().unwrap()).unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].sof, SET);
    assert_eq!(frames[0].cmd, 7);
    fs.finish().unwrap();

    // Payloads
    let wifi_raw = hex::decode(g["payloads"]["wifi_list_hex"].as_str().unwrap()).unwrap();
    let wifi_list = parse_wifi_list(&wifi_raw).unwrap();
    assert_eq!(wifi_list.len(), 2);
    assert_eq!(wifi_list[0].ssid, "TestWiFi");
    assert_eq!(wifi_list[0].rssi, -45);
    assert!(wifi_list[0].locked);
    assert_eq!(wifi_list[1].ssid, "Open");
    assert_eq!(wifi_list[1].rssi, -70);
    assert!(!wifi_list[1].locked);

    let creds = WifiCredentials::new("TestWiFi", "Pass!2026");
    let cfg = wifi_payload(&creds, "rtc.example.test:443", "api3.example.test", "/ota/v1").unwrap();
    assert_eq!(hex::encode(&cfg), g["payloads"]["wifi_cfg_hex"].as_str().unwrap());

    let proof_raw = hex::decode(g["payloads"]["proof_raw_hex"].as_str().unwrap()).unwrap();
    let proof = parse_identity_proof(&proof_raw).unwrap();
    assert_eq!(proof.serial, g["payloads"]["proof_parsed"]["serial"].as_str().unwrap());
    assert_eq!(proof.version, g["payloads"]["proof_parsed"]["version"].as_str().unwrap());
    assert_eq!(proof.nonce, g["payloads"]["proof_parsed"]["nonce"].as_str().unwrap());
    assert_eq!(proof.mac, g["payloads"]["proof_parsed"]["mac"].as_str().unwrap());
    assert_eq!(proof.timestamp, g["payloads"]["proof_parsed"]["timestamp"].as_str().unwrap());
    assert_eq!(proof.product_id().unwrap(), 0x030002);
    assert_eq!(proof.signature, g["payloads"]["proof_parsed"]["signature"].as_str().unwrap());
    reconcile_proof(&proof, &proof.serial, &proof.mac, 0x030002).unwrap();

    let lic = license_payload("ENC_DATA_B64", "TEMP_PUB_KEY", "NONCE_1234").unwrap();
    assert_eq!(hex::encode(&lic), g["payloads"]["license_hex"].as_str().unwrap());

    let prod = CatalogProduct::x783();
    let b1 = build_bind_request(&prod, &proof.serial, "C0:FF:EE:12:34:56", None).unwrap();
    assert_eq!(Value::Object(b1.as_map().unwrap()), g["payloads"]["bind1_json"]);
    let b2 = build_bind_request(&prod, &proof.serial, &proof.mac, Some(&proof)).unwrap();
    assert_eq!(Value::Object(b2.as_map().unwrap()), g["payloads"]["bind2_json"]);

    // Identity, manufacturer data, TargetPin fingerprint & workflow IDs
    let mfr = hex::decode(g["identity"]["mfr_raw_hex"].as_str().unwrap()).unwrap();
    let adv = parse_manufacturer("C0:FF:EE:12:34:56", &mfr).unwrap();
    assert_eq!(adv.mac, g["identity"]["adv_mac"].as_str().unwrap());
    assert_eq!(adv.product_id, g["identity"]["adv_product_id"].as_u64().unwrap() as u32);
    let pin = TargetPin::new("C0:FF:EE:12:34:56", "C0:FF:EE:12:34:56", &proof.serial);
    assert_eq!(
        target_fingerprint(&pin).unwrap(),
        g["identity"]["target_fingerprint"].as_str().unwrap()
    );
    let wf_base = workflow_id_for("acct-synth-42", "america", &proof.serial, "C0:FF:EE:12:34:56").unwrap();
    assert_eq!(wf_base, g["identity"]["workflow_base"].as_str().unwrap());
    assert_eq!(
        generation_workflow_id(&wf_base, 1),
        g["identity"]["workflow_gen1"].as_str().unwrap()
    );

    // Synthetic APK Signature Scheme v2 + AXML + ELF64/AArch64 extraction
    let syn_apk = B64.decode(g["apk_v2"]["apk_b64"].as_str().unwrap()).unwrap();
    let signer_sha = verify_apk_v2(&syn_apk).expect("synthetic APK v2 signature must verify");
    assert_eq!(signer_sha, g["apk_v2"]["signer_sha256"].as_str().unwrap());

    // Tampering 1 byte inside the APK must fail signature verification
    let mut tampered = syn_apk.clone();
    tampered[20] ^= 0x01;
    assert_eq!(verify_apk_v2(&tampered).unwrap_err().code, "package_signature_invalid");

    // Review with synthetic policy (must reject under real policy with package_signer_not_reviewed)
    assert_eq!(
        review_package_bytes(&syn_apk).unwrap_err().code,
        "package_signer_not_reviewed"
    );

    let lib_sha: &'static str = Box::leak(
        g["apk_v2"]["lib_sha256"]
            .as_str()
            .unwrap()
            .to_string()
            .into_boxed_str(),
    );
    let comp_sha: &'static str = Box::leak(
        g["apk_v2"]["companion_sha256"]
            .as_str()
            .unwrap()
            .to_string()
            .into_boxed_str(),
    );
    let impls = [Implementation {
        profile: "synthetic-test",
        library_size: g["apk_v2"]["lib_size"].as_u64().unwrap() as usize,
        library_sha256: lib_sha,
        companion_size: g["apk_v2"]["companion_size"].as_u64().unwrap() as usize,
        companion_sha256: comp_sha,
        factor_va: x783_onboarding::FACTOR_VA,
        extraction: "elf64-aarch64/pt-load/va-0x8b0/16",
        evidence: "golden",
    }];
    let mut signers = BTreeMap::new();
    signers.insert(signer_sha.clone(), "test".to_string());
    let policy = ReviewPolicy {
        signers,
        implementations: &impls,
    };
    let reviewed = review_package_bytes_with_policy(&syn_apk, &policy).unwrap();
    assert_eq!(reviewed.package, "com.ugreen.aiot.connect");
    assert_eq!(reviewed.version_code, Some(63));
    assert_eq!(reviewed.version_name, "1.5.2.0");
    assert_eq!(
        hex::encode(reviewed.factor.as_ref().unwrap().as_slice()),
        g["apk_v2"]["factor_hex"].as_str().unwrap()
    );

    // Unknown library with trusted signer -> package_incompatible_build + non-secret ReviewIdentity
    let mut signers_only = BTreeMap::new();
    signers_only.insert(signer_sha, "test".to_string());
    let incompat_policy = ReviewPolicy {
        signers: signers_only,
        implementations: &[],
    };
    let err = review_package_bytes_with_policy(&syn_apk, &incompat_policy).unwrap_err();
    assert_eq!(err.code, "package_incompatible_build");
    let rev = err.review.expect("ReviewIdentity must be populated");
    assert_eq!(rev.library_sha256, lib_sha);
    assert_eq!(rev.companion_sha256.as_deref(), Some(comp_sha));
}

// ----------------------------------------------------------------------------- 2. Audit A08 / A09 Hostile Inputs
fn build_minimal_zip(entries: &[(&str, &[u8], bool, Option<u32>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, content, deflate, lied_uncomp) in entries {
        let lfh_offset = out.len() as u32;
        let mut crc = flate2::Crc::new();
        crc.update(content);
        let crc_val = crc.sum();
        let (method, payload): (u16, Vec<u8>) = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::best());
            enc.write_all(content).unwrap();
            (8, enc.finish().unwrap())
        } else {
            (0, content.to_vec())
        };
        let uncomp_sz = lied_uncomp.unwrap_or(content.len() as u32);
        let comp_sz = payload.len() as u32;
        let name_b = name.as_bytes();

        // Local file header
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&crc_val.to_le_bytes());
        out.extend_from_slice(&comp_sz.to_le_bytes());
        out.extend_from_slice(&uncomp_sz.to_le_bytes());
        out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_b);
        out.extend_from_slice(&payload);

        // Central directory header
        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&crc_val.to_le_bytes());
        cd.extend_from_slice(&comp_sz.to_le_bytes());
        cd.extend_from_slice(&uncomp_sz.to_le_bytes());
        cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&lfh_offset.to_le_bytes());
        cd.extend_from_slice(name_b);
    }
    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    // EOCD
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn a08_hostile_axml_deflate_bomb_duplicate_and_elf_bounds() {
    // 1. Repeated-offset UTF-8 string pool deduplicates via Arc<str> (zero amplification)
    let repeat_count: u32 = 4000;
    let payload_len: usize = 4096;
    let header_size: u16 = 28;
    let strings_start: u32 = (header_size as u32) + 4 * repeat_count;
    let len_hi = (0x80 | (payload_len >> 8)) as u8;
    let len_lo = (payload_len & 0xFF) as u8;
    let mut entry = vec![len_hi, len_lo, len_hi, len_lo];
    entry.extend(std::iter::repeat_n(b'A', payload_len));
    entry.push(0);
    let total_size = strings_start + (entry.len() as u32);
    let mut chunk = Vec::new();
    chunk.extend_from_slice(&0x0001u16.to_le_bytes());
    chunk.extend_from_slice(&header_size.to_le_bytes());
    chunk.extend_from_slice(&total_size.to_le_bytes());
    chunk.extend_from_slice(&repeat_count.to_le_bytes());
    chunk.extend_from_slice(&0u32.to_le_bytes());
    chunk.extend_from_slice(&0x100u32.to_le_bytes());
    chunk.extend_from_slice(&strings_start.to_le_bytes());
    chunk.extend_from_slice(&0u32.to_le_bytes());
    for _ in 0..repeat_count {
        chunk.extend_from_slice(&0u32.to_le_bytes());
    }
    chunk.extend_from_slice(&entry);

    let strings = parse_axml_string_pool(&chunk).expect("deduped pool must parse");
    assert_eq!(strings.len(), 4000);
    assert!(Arc::ptr_eq(&strings[0], &strings[3999]));

    // 2. Deflate bomb with lied header uncompressed_size = 64 (actual 200 KiB)
    let big = vec![b'X'; 200_000];
    let bomb_zip = build_minimal_zip(&[("AndroidManifest.xml", &big, true, Some(64))]);
    let z = x783_onboarding::BoundedZip::open(&bomb_zip).unwrap();
    assert_eq!(
        z.read_bounded("AndroidManifest.xml", 1024).unwrap_err().code,
        "package_unreadable"
    );

    // 3. Duplicate nested APK names rejected
    let dup_bundle = build_minimal_zip(&[
        ("base.apk", b"not-zip", false, None),
        ("base.apk", b"not-zip", false, None),
    ]);
    assert_eq!(
        review_package_bytes(&dup_bundle).unwrap_err().code,
        "package_unreadable"
    );

    // 4. Writable PT_LOAD ELF rejected (must be read-only PF_R without PF_W)
    let mut elf = vec![0u8; 8104];
    elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
    elf[18..20].copy_from_slice(&183u16.to_le_bytes());
    elf[32..40].copy_from_slice(&64u64.to_le_bytes());
    elf[54..56].copy_from_slice(&56u16.to_le_bytes());
    elf[56..58].copy_from_slice(&1u16.to_le_bytes());
    elf[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf[68..72].copy_from_slice(&6u32.to_le_bytes()); // PF_R | PF_W (writable -> MUST reject!)
    elf[96..104].copy_from_slice(&8104u64.to_le_bytes());
    elf[104..112].copy_from_slice(&8104u64.to_le_bytes());
    assert_eq!(
        extract_elf_factor(&elf).unwrap_err().code,
        "unsupported_factor_artifact_layout"
    );

    // 5. Strict RTCX domain & duplicate JSON key rejection
    assert!(validate_rtcx_domain("rtcx.ugreeniot.com:443").is_ok());
    assert!(validate_rtcx_domain("https://rtcx.ugreeniot.com").is_err());
    assert!(validate_rtcx_domain("rtcx.ugreeniot.com:0").is_err());
    assert_eq!(
        parse_unique_json(br#"{"code":100000,"code":100000}"#).unwrap_err().code,
        "duplicate_account_json_key"
    );
}

// ----------------------------------------------------------------------------- 3. Official Download & Factor Store
type MockHttpResp = (u16, BTreeMap<String, String>, Vec<u8>);

struct MockDownloadOpener {
    responses: Mutex<BTreeMap<String, VecDeque<MockHttpResp>>>,
    calls: Mutex<Vec<String>>,
}

impl MockDownloadOpener {
    fn new() -> Self {
        Self {
            responses: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn push(&self, url: &str, status: u16, headers: BTreeMap<String, String>, body: Vec<u8>) {
        self.responses
            .lock()
            .unwrap()
            .entry(url.to_string())
            .or_default()
            .push_back((status, headers, body));
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl DownloadOpener for MockDownloadOpener {
    fn get_once(
        &self,
        url: &str,
        _timeout: Duration,
    ) -> BoxFuture<'_, Result<DownloadHttpResponse, OnboardingError>> {
        let u = url.to_string();
        self.calls.lock().unwrap().push(u.clone());
        let item = self
            .responses
            .lock()
            .unwrap()
            .get_mut(&u)
            .and_then(|q| q.pop_front());
        Box::pin(async move {
            let Some((status, headers, body)) = item else {
                return Err(OnboardingError::download("download_failed", ""));
            };
            Ok(DownloadHttpResponse {
                status,
                headers,
                body: DownloadBody::Bytes(body),
            })
        })
    }
}

#[tokio::test]
async fn official_download_policy_redirects_cancel_and_dpapi_recovery() {
    let tmp = TempDir::new().unwrap();
    let store_path = tmp.path().join("factor.dpapi");
    let g = load_golden();
    let syn_apk = B64.decode(g["apk_v2"]["apk_b64"].as_str().unwrap()).unwrap();
    // Pad synthetic APK to >= 64 KiB? Note MIN_PACKAGE is 64 KiB, so test with padded download or import.
    // First test offline manual import & unreadable factor recovery!
    let signer_sha = g["apk_v2"]["signer_sha256"].as_str().unwrap().to_string();
    let lib_sha: &'static str = Box::leak(
        g["apk_v2"]["lib_sha256"]
            .as_str()
            .unwrap()
            .to_string()
            .into_boxed_str(),
    );
    let comp_sha: &'static str = Box::leak(
        g["apk_v2"]["companion_sha256"]
            .as_str()
            .unwrap()
            .to_string()
            .into_boxed_str(),
    );
    let impls = [Implementation {
        profile: "synthetic-test",
        library_size: g["apk_v2"]["lib_size"].as_u64().unwrap() as usize,
        library_sha256: lib_sha,
        companion_size: g["apk_v2"]["companion_size"].as_u64().unwrap() as usize,
        companion_sha256: comp_sha,
        factor_va: x783_onboarding::FACTOR_VA,
        extraction: "elf64-aarch64/pt-load/va-0x8b0/16",
        evidence: "test",
    }];
    let mut signers = BTreeMap::new();
    signers.insert(signer_sha, "UGREEN download".to_string());
    let policy = ReviewPolicy {
        signers,
        implementations: &impls,
    };

    let apk_path = tmp.path().join("syn.apk");
    std::fs::write(&apk_path, &syn_apk).unwrap();
    let report = import_package(&apk_path, &store_path, Some(&policy)).unwrap();
    assert_eq!(report["created"], Value::Bool(true));
    assert_eq!(check_store(&store_path), FactorStoreState::Ready);
    assert!(factor_status(&store_path).ready);

    // Cached factor reuse makes ZERO network requests!
    let opener = MockDownloadOpener::new();
    let cached = acquire_official(&store_path, &opener, Some(&policy), None, None, false)
        .await
        .unwrap();
    assert_eq!(cached["cached"], Value::Bool(true));
    assert_eq!(opener.call_count(), 0);

    // Corrupt store -> stored_factor_unreadable -> set_aside_unreadable preserves old file
    let bad_path = tmp.path().join("bad_factor.dpapi");
    std::fs::write(&bad_path, b"corrupted").unwrap();
    assert_eq!(check_store(&bad_path), FactorStoreState::Unreadable);
    assert_eq!(
        acquire_official(&bad_path, &opener, Some(&policy), None, None, false)
            .await
            .unwrap_err()
            .code,
        "stored_factor_unreadable"
    );
    let kept = set_aside_unreadable(&bad_path, Some(1_766_000_000.0)).unwrap();
    assert!(kept.starts_with("bad_factor.dpapi.unreadable-"));
    assert!(tmp.path().join(&kept).exists());
    assert_eq!(check_store(&bad_path), FactorStoreState::Missing);

    // Redirect off dl-us.ugreeniot.com refused
    let dl_path = tmp.path().join("dl_factor.dpapi");
    let opener2 = MockDownloadOpener::new();
    let meta = json!({
        "success": true,
        "data": {
            "versionCode": 63,
            "versionName": "V1.5.2.0",
            "fileSize": 70000,
            "fileMd5": hex::encode(Md5::digest(vec![0u8; 70000])),
            "fileUrl": "https://dl-us.ugreeniot.com/connect.apk?sig=1"
        }
    });
    opener2.push(
        x783_onboarding::METADATA_URL,
        200,
        BTreeMap::new(),
        serde_json::to_vec(&meta).unwrap(),
    );
    let mut redir_hdr = BTreeMap::new();
    redir_hdr.insert("location".into(), "https://evil.example.com/connect.apk".into());
    opener2.push(
        "https://dl-us.ugreeniot.com/connect.apk?sig=1",
        302,
        redir_hdr,
        Vec::new(),
    );
    assert_eq!(
        acquire_official(&dl_path, &opener2, Some(&policy), None, None, false)
            .await
            .unwrap_err()
            .code,
        "download_redirect_refused"
    );

    // Older versionCode < 60 refused before download
    let opener3 = MockDownloadOpener::new();
    let old_meta = json!({
        "success": true,
        "data": {
            "versionCode": 59,
            "versionName": "V1.4.9",
            "fileSize": 70000,
            "fileMd5": "00000000000000000000000000000000",
            "fileUrl": "https://dl-us.ugreeniot.com/old.apk"
        }
    });
    opener3.push(
        x783_onboarding::METADATA_URL,
        200,
        BTreeMap::new(),
        serde_json::to_vec(&old_meta).unwrap(),
    );
    assert_eq!(
        acquire_official(&dl_path, &opener3, Some(&policy), None, None, false)
            .await
            .unwrap_err()
            .code,
        "official_release_not_reviewed"
    );
    assert_eq!(opener3.call_count(), 1);

    // Expired link (403)
    let opener4 = MockDownloadOpener::new();
    opener4.push(
        x783_onboarding::METADATA_URL,
        200,
        BTreeMap::new(),
        serde_json::to_vec(&meta).unwrap(),
    );
    opener4.push(
        "https://dl-us.ugreeniot.com/connect.apk?sig=1",
        403,
        BTreeMap::new(),
        Vec::new(),
    );
    assert_eq!(
        acquire_official(&dl_path, &opener4, Some(&policy), None, None, false)
            .await
            .unwrap_err()
            .code,
        "download_link_expired"
    );

    // Offline netpolicy blocks download before any request
    netpolicy::set_cloud_allowed(false);
    let opener5 = MockDownloadOpener::new();
    assert_eq!(
        acquire_official(&dl_path, &opener5, Some(&policy), None, None, true)
            .await
            .unwrap_err()
            .code,
        "cloud_disabled"
    );
    assert_eq!(opener5.call_count(), 0);
    netpolicy::set_cloud_allowed(true);

    // Cancellation stops download immediately
    let opener6 = MockDownloadOpener::new();
    opener6.push(
        x783_onboarding::METADATA_URL,
        200,
        BTreeMap::new(),
        serde_json::to_vec(&meta).unwrap(),
    );
    opener6.push(
        "https://dl-us.ugreeniot.com/connect.apk?sig=1",
        200,
        BTreeMap::new(),
        vec![0u8; 70000],
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        acquire_official(&dl_path, &opener6, Some(&policy), Some(&cancel), None, false)
            .await
            .unwrap_err()
            .code,
        "download_cancelled"
    );
}

// ----------------------------------------------------------------------------- 4. Local Official APKs (if present)
#[test]
fn real_official_apks_verify_v2_and_yield_identical_factor_if_present() {
    let root = repo_root();
    let paths: &[(&str, &str, &str, &str, &str)] = &[
        (
            "analysis/apk_provenance_20261025/official-connect-overseas-1.5.0.4.apk",
            "com.ugreen.aiot.connect",
            SIGNER_DIRECT,
            "zc-arm64-v1",
            "elf64-aarch64/pt-load/va-0x8b0/16",
        ),
        (
            "analysis/apk_provenance_20261025/official-connect-domestic-1.5.0.4.apk",
            "com.ugreen.iot.connect",
            SIGNER_DIRECT,
            "zc-arm64-v1",
            "elf64-aarch64/pt-load/va-0x8b0/16",
        ),
        (
            "analysis/apk_provenance_20261026/connect-overseas-1.5.2.0-63.apk",
            "com.ugreen.aiot.connect",
            SIGNER_DIRECT,
            "zc-arm64-v1",
            "elf64-aarch64/pt-load/va-0x8b0/16",
        ),
        (
            "analysis/apk_provenance_20261219/connect-overseas-1.7.0-78.apk",
            "com.ugreen.aiot.connect",
            SIGNER_DIRECT,
            "zc-arm64-v2",
            "elf64-aarch64/pt-load/va-0x910/16",
        ),
        (
            "extracted/apk/split_config.arm64_v8a.apk",
            "com.ugreen.aiot.connect",
            SIGNER_PLAY,
            "zc-arm64-v1",
            "elf64-aarch64/pt-load/va-0x8b0/16",
        ),
    ];

    let mut reference_factor: Option<Zeroizing<[u8; 16]>> = None;
    for &(rel, expected_pkg, expected_signer, expected_profile, expected_extraction) in paths {
        let full = root.join(rel);
        if !full.exists() {
            continue;
        }
        let rev = review_package_file(&full).unwrap_or_else(|e| panic!("{rel} failed: {e}"));
        assert_eq!(rev.package, expected_pkg);
        assert_eq!(rev.signer_sha256, expected_signer);
        assert_eq!(rev.profile, expected_profile);
        assert_eq!(rev.extraction, expected_extraction);
        assert_eq!(rev.provenance().extraction, expected_extraction);
        let fac = rev.factor.expect("factor extracted");
        if let Some(ref first) = reference_factor {
            assert_eq!(fac.as_slice(), first.as_slice(), "factor mismatch across official APKs");
        } else {
            reference_factor = Some(fac);
        }
    }
    assert!(
        x783_onboarding::checked_url(
            "https://static-aiot-us.ugreeniot.com/aiot/prod/app/test.apk",
            x783_onboarding::DOWNLOAD_HOSTS
        )
        .is_ok()
    );
    assert!(
        x783_onboarding::checked_url(
            "https://evil.ugreeniot.com/aiot/prod/app/test.apk",
            x783_onboarding::DOWNLOAD_HOSTS
        )
        .is_err()
    );
}

// ----------------------------------------------------------------------------- 5. Full Generation-6 Offline Simulation + Late Licence + Recovery
const SIM_FACTOR: [u8; 16] = [
    0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x01,
];
const SIM_ADDR: &str = "C0:FF:EE:12:34:56";
const SIM_MAC: &str = "C0FFEE123456";
const SIM_SERIAL: &str = "SYNTHX78300000001";
const SIM_SSID: &str = "BenchWiFi24";
const SIM_PASS: &str = "BenchPass!99";

#[derive(Default, Clone)]
struct SimFaults {
    drop_cmd: Option<u8>,
    late_cmd: Option<u8>,
    late_delay: Duration,
    duplicate_ee05: bool,
    fail_stop_notify: bool,
    reject_wifi_status: Option<u8>,
}

struct MockOnboardingConn {
    addr: String,
    mtu: u16,
    faults: SimFaults,
    tx_notify: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    connected: Mutex<bool>,
    disc_tx: watch::Sender<bool>,
    disc_rx: watch::Receiver<bool>,
    asm: Mutex<PacketAssembler>,
    stream: Mutex<FrameStream>,
    cipher: Mutex<Option<TrafficCipher>>,
    commands_seen: Arc<Mutex<Vec<(u8, u8)>>>,
}

impl MockOnboardingConn {
    fn new(addr: &str, faults: SimFaults, commands_seen: Arc<Mutex<Vec<(u8, u8)>>>) -> Self {
        let (disc_tx, disc_rx) = watch::channel(false);
        Self {
            addr: addr.to_string(),
            mtu: 517,
            faults,
            tx_notify: Mutex::new(None),
            connected: Mutex::new(true),
            disc_tx,
            disc_rx,
            asm: Mutex::new(PacketAssembler::new()),
            stream: Mutex::new(FrameStream::new()),
            cipher: Mutex::new(None),
            commands_seen,
        }
    }

    fn send_frame(&self, frame: &Frame) {
        let raw = frame.encode().unwrap();
        let chunks = packetize(&raw, 64).unwrap();
        if let Some(tx) = self.tx_notify.lock().unwrap().as_ref() {
            for ch in chunks {
                let _ = tx.send(ch);
            }
        }
    }

    fn send_encrypted(&self, sof: u8, cmd: u8, pt: &[u8]) {
        let ct = self
            .cipher
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .encrypt(pt)
            .unwrap();
        self.send_frame(&Frame::new(sof, cmd, ct));
    }

    fn handle_frame(&self, frame: Frame) {
        self.commands_seen
            .lock()
            .unwrap()
            .push((frame.sof, frame.cmd));

        if (frame.sof, frame.cmd) == (QUERY, 0xFF) {
            let r1 = frame.data;
            let r2 = vec![0xA5u8; 16];
            let cipher = TrafficCipher::derive(&SIM_FACTOR, &r1, &r2).unwrap();
            let mut echo = Vec::with_capacity(32);
            echo.extend_from_slice(&r1);
            echo.extend_from_slice(&r2);
            let ct = cipher.encrypt(&echo).unwrap();
            *self.cipher.lock().unwrap() = Some(cipher);
            let mut resp = r2;
            resp.extend_from_slice(&ct);
            self.send_frame(&Frame::new(QUERY, 0xFF, resp));
            return;
        }

        // Decrypt incoming command
        let plain = self
            .cipher
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .decrypt(&frame.data)
            .unwrap();

        if self.faults.drop_cmd == Some(frame.cmd) {
            return;
        }

        match (frame.sof, frame.cmd) {
            (QUERY, 5) => {
                self.send_encrypted(QUERY, 5, SIM_SERIAL.as_bytes());
            }
            (QUERY, 4) => {
                let mut list = vec![1u8, SIM_SSID.len() as u8];
                list.extend_from_slice(SIM_SSID.as_bytes());
                list.push((-48i8) as u8);
                list.push(1u8);
                self.send_encrypted(QUERY, 4, &list);
            }
            (SET, 7) => {
                let _ = plain;
                self.send_encrypted(SET, 7, &[0x00]);
                let status = self.faults.reject_wifi_status.unwrap_or(0x00);
                self.send_encrypted(NOTIFY, 5, &[status]);
            }
            (QUERY, 3) => {
                let mut proof = Vec::new();
                proof.extend_from_slice(SIM_SERIAL.as_bytes());
                proof.extend_from_slice(b"1.02");
                proof.extend_from_slice(b"0123456789ABCDEF");
                proof.extend_from_slice(&[2, 0, 2, 6, 1, 2, 1, 9, 1, 5]);
                proof.extend_from_slice(&hex::decode(SIM_MAC).unwrap());
                proof.extend_from_slice(&[3, 0x03, 0x00, 0x02]);
                proof.push(16);
                proof.extend_from_slice(b"SIGBYTES01234567");
                self.send_encrypted(QUERY, 3, &proof);
                if self.faults.duplicate_ee05 {
                    // Reproduce real generation-5/6 duplicate EE 05 right after AA03!
                    self.send_encrypted(NOTIFY, 5, &[0x00]);
                }
            }
            (SET, 8) => {
                if self.faults.late_cmd == Some(8) {
                    let tx = self.tx_notify.lock().unwrap().clone();
                    let ct = self
                        .cipher
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .encrypt(&[0x00])
                        .unwrap();
                    let raw = Frame::new(SET, 8, ct).encode().unwrap();
                    let delay = self.faults.late_delay;
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        if let Some(t) = tx {
                            let _ = t.send(raw);
                        }
                    });
                } else {
                    self.send_encrypted(SET, 8, &[0x00]);
                }
            }
            _ => {}
        }
    }
}

impl BleConnection for MockOnboardingConn {
    fn address(&self) -> &str {
        &self.addr
    }
    fn mtu(&self) -> u16 {
        self.mtu
    }
    fn is_connected(&self) -> bool {
        *self.connected.lock().unwrap()
    }
    fn subscribe_disconnect(&self) -> watch::Receiver<bool> {
        self.disc_rx.clone()
    }
    fn start_notify(&self) -> BleBoxFuture<'_, Result<mpsc::UnboundedReceiver<Vec<u8>>, BleError>> {
        Box::pin(async move {
            let (tx, rx) = mpsc::unbounded_channel();
            *self.tx_notify.lock().unwrap() = Some(tx);
            Ok(rx)
        })
    }
    fn stop_notify(&self) -> BleBoxFuture<'_, Result<(), BleError>> {
        Box::pin(async move {
            if self.faults.fail_stop_notify {
                return Err(BleError::gatt("notify release failed"));
            }
            *self.tx_notify.lock().unwrap() = None;
            Ok(())
        })
    }
    fn write_with_response<'a>(&'a self, data: &'a [u8]) -> BleBoxFuture<'a, Result<(), BleError>> {
        let bytes = data.to_vec();
        Box::pin(async move {
            let full = self.asm.lock().unwrap().feed(&bytes).unwrap();
            if let Some(raw) = full {
                let frames = self.stream.lock().unwrap().feed(&raw).unwrap();
                for f in frames {
                    self.handle_frame(f);
                }
            }
            Ok(())
        })
    }
    fn disconnect_and_release(&self) -> BleBoxFuture<'_, Result<(), BleError>> {
        Box::pin(async move {
            *self.connected.lock().unwrap() = false;
            let _ = self.disc_tx.send(true);
            Ok(())
        })
    }
}

struct MockOnboardingRadio {
    faults: Mutex<SimFaults>,
    commands_seen: Arc<Mutex<Vec<(u8, u8)>>>,
}

impl MockOnboardingRadio {
    fn new(faults: SimFaults) -> Self {
        Self {
            faults: Mutex::new(faults),
            commands_seen: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl BleRadio for MockOnboardingRadio {
    fn adapter_le_supported(&self) -> BleBoxFuture<'_, Result<bool, BleError>> {
        Box::pin(async { Ok(true) })
    }
    fn watch_advertisements(
        &self,
        _mode: ScanMode,
        _cancel: CancellationToken,
    ) -> BleBoxFuture<'_, Result<mpsc::UnboundedReceiver<BleAdv>, BleError>> {
        Box::pin(async move {
            let (tx, rx) = mpsc::unbounded_channel();
            let mut mfr = BTreeMap::new();
            let mut payload = vec![0x01, 0x02, 0x03, 0x00, 0x02];
            payload.extend_from_slice(&hex::decode(SIM_MAC).unwrap());
            payload.extend_from_slice(&[0x00, 0x05]);
            // WinRT LE company id for BE 0x0FA6 is 0xA60F
            mfr.insert(0xA60Fu16, payload);
            let _ = tx.send(BleAdv {
                address: SIM_ADDR.to_string(),
                bluetooth_address: 0xC0FF_EE12_3456,
                name: Some("UGREEN X783".into()),
                rssi: Some(-50),
                service_uuids: vec![],
                manufacturer_data: mfr,
                timestamp: 1_900_000_000.0,
            });
            Ok(rx)
        })
    }
    fn connect<'a>(
        &'a self,
        _bluetooth_address: u64,
        address_str: &'a str,
        _timeout: Duration,
    ) -> BleBoxFuture<'a, Result<Arc<dyn BleConnection>, BleError>> {
        let addr = address_str.to_string();
        let faults = self.faults.lock().unwrap().clone();
        let seen = self.commands_seen.clone();
        Box::pin(async move {
            Ok(Arc::new(MockOnboardingConn::new(&addr, faults, seen)) as Arc<dyn BleConnection>)
        })
    }
    fn windows_link_status(&self, _bluetooth_address: u64) -> BleBoxFuture<'_, WindowsLinkStatus> {
        Box::pin(async { WindowsLinkStatus::Disconnected })
    }
}

struct MockCloudState {
    bound: bool,
    bind1_count: usize,
    bind2_count: usize,
    reject_bind1_code: Option<i64>,
    sent_routes: Vec<(String, String)>,
}

struct MockAccountHttp {
    region: String,
    state: Arc<Mutex<MockCloudState>>,
    scope: Option<Arc<Mutex<x783_onboarding::WriteScope>>>,
}

impl OnboardingHttp for MockAccountHttp {
    fn region(&self) -> &str {
        &self.region
    }
    fn request(
        &self,
        method: &str,
        path: &str,
        _headers: BTreeMap<String, String>,
        body: Option<Map<String, Value>>,
    ) -> BoxFuture<'_, Result<Value, OnboardingError>> {
        let m = method.to_string();
        let p = path.to_string();
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .sent_routes
                .push((m.clone(), p.clone()));
            if m == "GET" && p == "/app/v1/variety/getAppInfo" {
                return Ok(json!({"code": 100000, "data": {"sigDomain": "rtcx.ugreeniot.com:443"}}));
            }
            if m == "GET" && p == "/app/v1/variety/deviceList" {
                let bound = self.state.lock().unwrap().bound;
                let list = if bound {
                    vec![json!({
                        "deviceType": "smart_charger",
                        "productSerialNo": "030002",
                        "deviceUniqueCode": SIM_SERIAL,
                        "deviceMac": SIM_MAC,
                        "deviceName": X783_CATALOG_NAME,
                        "extra": {"iotId": "iot-sim-001", "productKey": "pk-sim-001"}
                    })]
                } else {
                    vec![]
                };
                return Ok(json!({"code": 100000, "data": list}));
            }
            if m == "POST" && p == "/app/v1/variety/bind" {
                let body_map = body.unwrap();
                if let Some(ref sc) = self.scope {
                    sc.lock().unwrap().consume_bind(&body_map)?;
                }
                let phase = body_map["extra"]["connectType"].as_i64().unwrap();
                let reply = if phase == 1 {
                    let mut st = self.state.lock().unwrap();
                    st.bind1_count += 1;
                    if let Some(code) = st.reject_bind1_code {
                        json!({"code": code, "data": null})
                    } else {
                        // Reproduce real generation-5/6 bind-1 null cloud identity fields!
                        json!({
                            "code": 100000,
                            "data": {
                                "iotId": null,
                                "productKey": null,
                                "deviceName": null,
                                "ugreenHost": "https://api3.ugreeniot.com",
                                "otaUri": "/ota/v1",
                                "host": "extra-ignored"
                            }
                        })
                    }
                } else {
                    let mut st = self.state.lock().unwrap();
                    st.bind2_count += 1;
                    st.bound = true;
                    json!({
                        "code": 100000,
                        "data": {
                            "iotId": "iot-sim-001",
                            "productKey": "pk-sim-001",
                            "deviceName": X783_CATALOG_NAME,
                            "ugreenHost": "https://api3.ugreeniot.com",
                            "otaUri": "/ota/v1",
                            "encryptData": "ENC_DATA_SIM",
                            "tempPublicKey": "TEMP_PK_SIM",
                            "nonce": "NONCE_SIM"
                        }
                    })
                };
                if let Some(ref sc) = self.scope {
                    sc.lock().unwrap().record_bind_response(&reply);
                }
                return Ok(reply);
            }
            Err(OnboardingError::state("account_http_route_not_permitted"))
        })
    }
    fn close(&self) {}
}

struct MockGatewayTransport {
    online: Mutex<bool>,
    now_s: f64,
    queried: Mutex<bool>,
}

impl GatewayTransport for MockGatewayTransport {
    fn post(
        &self,
        url: &str,
        _headers: BTreeMap<String, String>,
        raw_body: Vec<u8>,
    ) -> BoxFuture<'_, Result<GatewayReply, OnboardingError>> {
        let u = url.to_string();
        Box::pin(async move {
            let online = *self.online.lock().unwrap();
            if u.ends_with("/client/thing/status/get") {
                return Ok(GatewayReply {
                    status: 200,
                    data: json!({"code": 200, "data": {"status": if online { 1 } else { 3 }}})
                        .as_object()
                        .unwrap()
                        .clone(),
                    date: String::new(),
                });
            }
            if u.ends_with("/client/thing/properties/set") {
                let v: Value = serde_json::from_slice(&raw_body).unwrap();
                assert_eq!(
                    v["params"]["items"]["PT_data"].as_str(),
                    Some(expected_aa06_query_hex().as_str())
                );
                *self.queried.lock().unwrap() = true;
                // Reproduce real generation-6 "data": null ack on properties/set!
                return Ok(GatewayReply {
                    status: 200,
                    data: json!({"code": 200, "data": null})
                        .as_object()
                        .unwrap()
                        .clone(),
                    date: String::new(),
                });
            }
            if u.ends_with("/client/thing/properties/get/all") {
                let queried = *self.queried.lock().unwrap();
                let stamp_ms = if queried {
                    (self.now_s + 0.5) * 1000.0
                } else {
                    (self.now_s - 30.0) * 1000.0
                };
                let aa06 = Frame::new(QUERY, 6, vec![0u8; 63]).encode().unwrap();
                return Ok(GatewayReply {
                    status: 200,
                    data: json!({
                        "code": 200,
                        "data": {
                            "propertyMap": {
                                "PT_data": [{"time": stamp_ms, "value": hex::encode_upper(aa06)}]
                            }
                        }
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                    date: String::new(),
                });
            }
            Err(OnboardingError::state("gateway_endpoint_not_permitted"))
        })
    }
    fn close(&self) {}
}

fn sim_account_context(now: f64) -> AccountContext {
    AccountContext {
        region: "america".into(),
        country_code: Some("US".into()),
        language: "en-US".into(),
        account_id: Zeroizing::new("acct-sim-1".into()),
        access_token: Zeroizing::new("hdr.payload.sig".into()),
        expires_at: now + 3600.0,
        profile_country_code: Some("US".into()),
        refresh_token: None,
    }
}

fn sim_telemetry(now: f64, online: bool) -> Arc<CloudTelemetry> {
    let gw_state = json!({
        "version": 1,
        "region": "america",
        "gateway": {
            "token": "gw-tok-sim",
            "client_key": "gw-ck-sim",
            "expires": now + 7200.0,
            "app": {
                "appKey": "app-k",
                "appSecret": "app-s",
                "appGatewayDomain": "gw.ugreeniot.com"
            }
        }
    });
    let creds =
        GatewayCredentials::from_state(gw_state.as_object().unwrap(), "america", now).unwrap();
    let tx = Arc::new(MockGatewayTransport {
        online: Mutex::new(online),
        now_s: now,
        queried: Mutex::new(false),
    });
    Arc::new(
        CloudTelemetry::new(
            creds,
            SIM_SERIAL,
            SIM_MAC,
            tx,
            Duration::from_millis(1),
            3,
            Some(Box::new(move || now)),
        )
        .unwrap(),
    )
}

#[tokio::test]
async fn full_generation6_provisioning_with_duplicate_ee05_and_a01_cleanup() {
    let tmp = TempDir::new().unwrap();
    let now = 1_900_000_000.0;
    let prov_dir = ProvisioningDir::new(tmp.path().join("provisioning"));
    let radio = MockOnboardingRadio::new(SimFaults {
        duplicate_ee05: true,
        fail_stop_notify: true, // Audit A01: notify-release failure after COMPLETE must NOT fail run!
        ..Default::default()
    });
    let provider: Arc<dyn FactorProvider> = Arc::new(MemoryFactor::new(&SIM_FACTOR).unwrap());

    // 1. Passive scan
    let cancel = CancellationToken::new();
    let found = scan_x783(&radio, 0.2, cancel).await.unwrap();
    assert_eq!(found.len(), 1);
    let cand = found[0].clone();

    // 2. Read-only survey (AA FF -> AA 05 -> AA 04)
    let surv: SurveyResult = survey(&radio, &cand, provider.clone(), 5.0).await.unwrap();
    assert_eq!(surv.serial, SIM_SERIAL);
    assert_eq!(surv.networks.len(), 1);
    assert_eq!(surv.networks[0].ssid, SIM_SSID);

    // 3. Provision (generation 6 faithful sequence)
    radio.commands_seen.lock().unwrap().clear();
    let cloud_state = Arc::new(Mutex::new(MockCloudState {
        bound: false,
        bind1_count: 0,
        bind2_count: 0,
        reject_bind1_code: None,
        sent_routes: Vec::new(),
    }));
    let journal = Arc::new(Mutex::new(prov_dir.open_journal().unwrap()));
    let read_http: Arc<dyn OnboardingHttp> = Arc::new(MockAccountHttp {
        region: "america".into(),
        state: cloud_state.clone(),
        scope: None,
    });
    let bind_state = cloud_state.clone();
    let states = Arc::new(Mutex::new(Vec::<String>::new()));
    let states_cb = states.clone();
    let diag_path = prov_dir.new_run_diagnostics_path();
    let ctx = sim_account_context(now);
    let telemetry = sim_telemetry(now, true);

    let outcome = provision_with_adapters(
        &surv,
        &cand,
        &radio,
        provider,
        &ctx,
        WifiCredentials::new(SIM_SSID, SIM_PASS),
        telemetry,
        journal.clone(),
        read_http,
        move |scope| {
            Ok(Arc::new(MockAccountHttp {
                region: "america".into(),
                state: bind_state,
                scope: Some(scope),
            }))
        },
        5.0,
        Some(5.0),
        Some(5.0),
        Some(Duration::from_millis(10)),
        Some(diag_path.clone()),
        None,
        Some(Box::new(move |st| {
            states_cb.lock().unwrap().push(st.name().to_string());
        })),
        Some(now),
    )
    .await
    .expect("generation-6 provisioning must succeed");

    assert_eq!(outcome.device.serial, SIM_SERIAL);
    assert_eq!(outcome.device.iot_id, "iot-sim-001");
    assert_eq!(outcome.cleanup, "notify_release_failed");
    assert_eq!(outcome.link, "closed");
    assert_eq!(outcome.finalization, "ok");

    // Verify exact BLE command schedule: NO SET 0D!
    let cmds = radio.commands_seen.lock().unwrap().clone();
    assert_eq!(
        cmds,
        vec![
            (QUERY, 0xFF),
            (QUERY, 5),
            (QUERY, 4),
            (QUERY, 4),
            (SET, 7),
            (QUERY, 3),
            (SET, 8),
        ]
    );
    assert!(!cmds.contains(&(SET, 13)), "SET 0D must NEVER be sent to X783");

    // Verify journal recorded all 4 phases accepted + in-run completion
    let j = journal.lock().unwrap();
    let wf = workflow_id_for("acct-sim-1", "america", SIM_SERIAL, SIM_MAC).unwrap();
    assert!(j.all_accepted(&wf));
    assert!(j.completed(&wf));
    assert_eq!(j.reconciliations(&wf), vec![IN_RUN_COMPLETION_KIND]);
    assert!(j.unconfirmed().is_empty());

    // Verify secret-free diagnostics JSON recorded notification_discarded & bind_replies
    let diag_text = std::fs::read_to_string(&diag_path).unwrap();
    assert!(diag_text.contains("notification_discarded"));
    assert!(diag_text.contains("bind_replies"));
    assert!(!diag_text.contains(SIM_PASS));
    assert!(!diag_text.contains(SIM_SSID));
    assert!(!diag_text.contains("ENC_DATA_SIM"));
}

#[tokio::test]
async fn late_licence_uncertain_completed_by_readonly_cloud_proof_and_recovery_generations() {
    let tmp = TempDir::new().unwrap();
    let now = 1_900_000_000.0;
    let prov_dir = ProvisioningDir::new(tmp.path().join("prov_late"));
    let provider: Arc<dyn FactorProvider> = Arc::new(MemoryFactor::new(&SIM_FACTOR).unwrap());

    // Scenario A: SET 08 drops -> BLE_LICENSE uncertain -> read-only Cloud proof completes it
    let radio_drop = MockOnboardingRadio::new(SimFaults {
        drop_cmd: Some(8),
        ..Default::default()
    });
    let cand = scan_x783(&radio_drop, 0.2, CancellationToken::new())
        .await
        .unwrap()
        .remove(0);
    let surv = survey(&radio_drop, &cand, provider.clone(), 5.0).await.unwrap();

    let cloud_state = Arc::new(Mutex::new(MockCloudState {
        bound: false,
        bind1_count: 0,
        bind2_count: 0,
        reject_bind1_code: None,
        sent_routes: Vec::new(),
    }));
    let journal = Arc::new(Mutex::new(prov_dir.open_journal().unwrap()));
    let ctx = sim_account_context(now);
    let read_http: Arc<dyn OnboardingHttp> = Arc::new(MockAccountHttp {
        region: "america".into(),
        state: cloud_state.clone(),
        scope: None,
    });
    let bind_state = cloud_state.clone();
    let err = provision_with_adapters(
        &surv,
        &cand,
        &radio_drop,
        provider.clone(),
        &ctx,
        WifiCredentials::new(SIM_SSID, SIM_PASS),
        sim_telemetry(now, true),
        journal.clone(),
        read_http,
        move |scope| {
            Ok(Arc::new(MockAccountHttp {
                region: "america".into(),
                state: bind_state,
                scope: Some(scope),
            }))
        },
        0.4,
        Some(0.4),
        Some(0.25),
        Some(Duration::from_millis(10)),
        None,
        None,
        None,
        Some(now),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "operation_timed_out");

    let wf = workflow_id_for("acct-sim-1", "america", SIM_SERIAL, SIM_MAC).unwrap();
    drop(journal);
    let j = prov_dir.open_journal().unwrap();
    let map = j.entries_map(&wf);
    assert_eq!(map.get("BLUETOOTH").map(String::as_str), Some("accepted"));
    assert_eq!(map.get("BLE_WIFI").map(String::as_str), Some("accepted"));
    assert_eq!(map.get("WIFI").map(String::as_str), Some("accepted"));
    assert_eq!(map.get("BLE_LICENSE").map(String::as_str), Some("uncertain"));
    assert!(j.cloud_verifiable(&wf));
    assert!(!j.all_accepted(&wf));
    assert_eq!(j.unconfirmed(), vec![wf.clone()]);

    // unconfirmed_in_account finds the charger read-only
    let check_http = MockAccountHttp {
        region: "america".into(),
        state: cloud_state.clone(),
        scope: None,
    };
    let listed = unconfirmed_in_account(&ctx, &j, &check_http, Some(now))
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].serial, SIM_SERIAL);

    // verify_completion proves online + fresh AA 06 read-only and records LICENCE_COMPLETION_KIND
    let routes_before = cloud_state.lock().unwrap().sent_routes.len();
    let verify_http = MockAccountHttp {
        region: "america".into(),
        state: cloud_state.clone(),
        scope: None,
    };
    let dev = verify_completion(
        SIM_SERIAL,
        SIM_MAC,
        &ctx,
        &j,
        sim_telemetry(now, true).as_ref(),
        &verify_http,
        Some(now),
    )
    .await
    .unwrap();
    assert_eq!(dev.serial, SIM_SERIAL);
    assert_eq!(
        &cloud_state.lock().unwrap().sent_routes[routes_before..],
        &[("GET".to_string(), "/app/v1/variety/deviceList".to_string())]
    );
    assert_eq!(j.reconciliations(&wf), vec![LICENCE_COMPLETION_KIND]);
    assert!(j.completed(&wf));
    assert!(j.unconfirmed().is_empty());
    // BLE_LICENSE stays 'uncertain' (append-only never rewrites!)
    assert_eq!(
        j.entries_map(&wf).get("BLE_LICENSE").map(String::as_str),
        Some("uncertain")
    );

    // Scenario B: Recovery after unfinished run -> refused while listed -> opens gen 1 when absent
    let rec_http_listed = MockAccountHttp {
        region: "america".into(),
        state: cloud_state.clone(),
        scope: None,
    };
    assert_eq!(
        recover(&surv, &ctx, &j, &rec_http_listed, Some(now + 10.0))
            .await
            .unwrap_err()
            .code,
        "charger_still_in_account_remove_it_first"
    );

    // Remove from account -> recovery records verified_absent_after_reset & opens gen 1
    cloud_state.lock().unwrap().bound = false;
    let rec_http_absent = MockAccountHttp {
        region: "america".into(),
        state: cloud_state.clone(),
        scope: None,
    };
    let rec = recover(&surv, &ctx, &j, &rec_http_absent, Some(now + 10.0))
        .await
        .unwrap();
    assert!(rec.recovery_needed);
    assert_eq!(rec.generation_opened, Some(1));
    assert!(
        j.reconciliations(&wf)
            .contains(&RECOVERY_VERIFIED_ABSENT.to_string())
    );
    assert_eq!(j.active_generation(&wf).number, 1);

    // PendingCompletion DPAPI round-trip & superseded_before filtering
    let pend = PendingCompletion {
        serial: SIM_SERIAL.into(),
        mac: SIM_MAC.into(),
        address: SIM_ADDR.into(),
        region: "america".into(),
    };
    prov_dir.save_pending_completion(&pend).unwrap();
    assert_eq!(
        prov_dir.load_pending_completion(None).unwrap().serial,
        SIM_SERIAL
    );
    assert!(prov_dir.load_pending_completion(Some(f64::MAX)).is_none());
    prov_dir.clear_pending_completion();
    assert!(prov_dir.load_pending_completion(None).is_none());
}

#[test]
fn write_scope_and_journal_append_only_invariants() {
    let tmp = TempDir::new().unwrap();
    let jpath = tmp.path().join("journal.sqlite");
    let journal = BindJournal::open(&jpath).unwrap();
    let pin = TargetPin::new(SIM_ADDR, SIM_MAC, SIM_SERIAL);
    let wf = workflow_id_for("acct-1", "america", SIM_SERIAL, SIM_MAC).unwrap();

    // Open scope & verify strict step ordering and exact payload enforcement
    let mut scope = open_user_confirmed_scope(
        &pin,
        &journal,
        &wf,
        WifiCredentials::new(SIM_SSID, SIM_PASS),
        "rtcx.ugreeniot.com:443",
        tmp.path().join("audit.jsonl"),
        Some(Box::new(|| 1_900_000_000.0)),
    )
    .unwrap();

    // SET 0D is never authorized
    assert_eq!(
        scope
            .approve_ble(SET, 13, b"\x01user", b"wire")
            .unwrap_err()
            .code,
        "write_command_not_authorized"
    );
    assert!(scope.closed);

    // Fresh scope: SET 07 before BIND_1 fails out of order
    let mut scope2 = open_user_confirmed_scope(
        &pin,
        &journal,
        &wf,
        WifiCredentials::new(SIM_SSID, SIM_PASS),
        "rtcx.ugreeniot.com:443",
        tmp.path().join("audit.jsonl"),
        Some(Box::new(|| 1_900_000_000.0)),
    )
    .unwrap();
    assert_eq!(
        scope2
            .approve_ble(SET, 7, b"anything", b"wire")
            .unwrap_err()
            .code,
        "write_operation_out_of_order"
    );

    // Journal append-only enforcement: DELETE and invalid UPDATE abort via SQLite triggers
    journal.reserve(&wf, "BLUETOOTH", b"req1").unwrap();
    journal.record(&wf, "BLUETOOTH", "accepted").unwrap();
    // Cannot transition accepted -> rejected
    assert!(journal.record(&wf, "BLUETOOTH", "rejected").is_err());
    // Direct SQL DELETE must be rejected by bind_attempt_no_delete trigger
    let raw = rusqlite::Connection::open(&jpath).unwrap();
    let del = raw.execute("DELETE FROM bind_attempt", []);
    assert!(del.is_err(), "DELETE trigger must block deletion");
    let upd = raw.execute("UPDATE bind_attempt SET status='uncertain'", []);
    assert!(upd.is_err(), "UPDATE trigger must block modifying accepted row");

    // Verify friendly() formatting helper
    assert!(friendly("account_bind_rejected", Some(100003), "").contains("100003"));
    assert!(friendly("package_wrong_application", None, "com.example.other").contains("com.example.other"));
    assert!(!friendly("package_wrong_application", None, "bad\nline").contains("bad"));

    // Verify FactorStore A09 create-only
    let fp = tmp.path().join("factor.dpapi");
    let store = FactorStore::new(&fp);
    store.store(&SIM_FACTOR).unwrap();
    assert!(store.store(&SIM_FACTOR).is_err());
    assert_eq!(store.load().unwrap().as_slice(), &SIM_FACTOR);
}

#[tokio::test]
async fn lookup_rtcx_domain_validates_host_and_port() {
    let state = Arc::new(Mutex::new(MockCloudState {
        bound: false,
        bind1_count: 0,
        bind2_count: 0,
        reject_bind1_code: None,
        sent_routes: Vec::new(),
    }));
    let http = MockAccountHttp {
        region: "america".into(),
        state,
        scope: None,
    };
    let ctx = sim_account_context(1_900_000_000.0);
    let dom = lookup_rtcx_domain(&http, &ctx, 1_900_000_000.0).await.unwrap();
    assert_eq!(dom, "rtcx.ugreeniot.com:443");
    let _ = Path::new(".");
}
