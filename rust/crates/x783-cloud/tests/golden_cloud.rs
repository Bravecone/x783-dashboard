//! Phase R2 Golden Test Vector verification against `rust/golden/r2_cloud_vectors.json`
//! exported directly from the authoritative Python Cloud implementation.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use x783_cloud::{
    GatewaySessionState, WallpaperAdjust, account_tag, build_string_to_sign, client_unique_key,
    content_md5_b64, is_safe_ugreen_url, match_charger, path_of, session_order, sign_rtcx,
};

fn load_vectors() -> Value {
    let raw = include_str!("../../../golden/r2_cloud_vectors.json");
    serde_json::from_str(raw).expect("valid r2_cloud_vectors.json")
}

#[test]
fn golden_rtcx_signing_and_client_keys() {
    let v = load_vectors();
    let s = &v["rtcx_signing"];
    let raw_body = STANDARD
        .decode(s["raw_body_b64"].as_str().unwrap())
        .unwrap();
    let md5 = content_md5_b64(&raw_body);
    assert_eq!(md5, s["content_md5"].as_str().unwrap());

    let sts = build_string_to_sign(
        s["accept"].as_str().unwrap(),
        &md5,
        s["content_type"].as_str().unwrap(),
        s["app_key"].as_str().unwrap(),
        s["nonce"].as_str().unwrap(),
        s["timestamp"].as_str().unwrap(),
        s["path"].as_str().unwrap(),
    );
    let sig = sign_rtcx(s["app_secret"].as_str().unwrap(), &sts);
    assert_eq!(sig, s["expected_signature"].as_str().unwrap());

    for (uid, expected) in v["client_keys"].as_object().unwrap() {
        assert_eq!(
            client_unique_key(uid),
            expected.as_str().unwrap(),
            "client_unique_key mismatch for {uid:?}"
        );
    }

    for entry in v["account_tags"].as_array().unwrap() {
        let r = entry["region"].as_str().unwrap();
        let u = entry["user_id"].as_str().unwrap();
        assert_eq!(account_tag(r, u), entry["tag"].as_str().unwrap());
    }
}

#[test]
fn golden_gateway_export_schema_roundtrip() {
    let v = load_vectors();
    let py_map = v["gateway_exported_schema"].as_object().unwrap();
    let parsed = GatewaySessionState::from_json_map(py_map)
        .expect("Rust must parse Python Gateway.export_session() verbatim");
    assert_eq!(parsed.domain, "iot-test.ugreeniot.com");
    assert_eq!(parsed.app_key, "synthetic_app_key_999");
    assert_eq!(parsed.app_secret, "synthetic_app_secret_xyz");
    assert_eq!(parsed.auth_flag, "3C");
    assert_eq!(parsed.lineage, "abcd1234");
    assert_eq!(parsed.generation, 3);

    let re_exported = parsed.to_json_map();
    let app = re_exported["app"].as_object().unwrap();
    assert_eq!(app["appKey"].as_str().unwrap(), "synthetic_app_key_999");
    assert_eq!(app["appSecret"].as_str().unwrap(), "synthetic_app_secret_xyz");
    assert_eq!(
        app["appGatewayDomain"].as_str().unwrap(),
        "iot-test.ugreeniot.com"
    );
    assert_eq!(re_exported["token"].as_str().unwrap(), "synthetic_iot_token_v1");
    assert_eq!(
        re_exported["refresh_token"].as_str().unwrap(),
        "synthetic_refresh_token_v1"
    );
}

#[test]
fn golden_session_order_matrix() {
    let v = load_vectors();
    let parse_state = |o: &Value| GatewaySessionState {
        token: o["token"].as_str().unwrap().into(),
        refresh_token: o["refresh_token"].as_str().unwrap().into(),
        generation: o["generation"].as_i64().unwrap(),
        lineage: o["lineage"].as_str().unwrap().into(),
        issued: o["issued"].as_f64().unwrap(),
        expires: o["expires"].as_f64().unwrap(),
        ..Default::default()
    };
    for case in v["session_order"].as_array().unwrap() {
        let cur = parse_state(&case["current"]);
        let off = parse_state(&case["offered"]);
        let got = session_order(&cur, &off).as_str();
        assert_eq!(got, case["expected"].as_str().unwrap());
    }
}

#[test]
fn golden_match_charger_and_a17_and_wallpaper_adjust() {
    let v = load_vectors();
    for case in v["match_charger"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let addr = case["ble_address"].as_str().unwrap();
        let devs = case["devices"].as_array().unwrap();
        let res = match_charger(devs, addr);
        if case["ok"].as_bool().unwrap() {
            let m = res.unwrap_or_else(|e| panic!("case {name} expected Ok, got {e}"));
            assert_eq!(m.match_kind.as_str(), case["match_kind"].as_str().unwrap());
            assert_eq!(m.iot_id, case["iot_id"].as_str().unwrap());
            assert_eq!(m.device_code, case["device_code"].as_str().unwrap());
        } else {
            assert!(res.is_err(), "case {name} expected Err");
        }
    }

    for case in v["a17_safe_urls"].as_array().unwrap() {
        let u = case["url"].as_str().unwrap();
        assert_eq!(
            is_safe_ugreen_url(u),
            case["safe"].as_bool().unwrap(),
            "A17 safe_url mismatch for {u}"
        );
    }

    for case in v["stats_path_of"].as_array().unwrap() {
        let u = case["url"].as_str().unwrap();
        assert_eq!(path_of(u), case["path"].as_str().unwrap());
    }

    for case in v["wallpaper_adjust"].as_array().unwrap() {
        let iw = case["img_w"].as_u64().unwrap() as u32;
        let ih = case["img_h"].as_u64().unwrap() as u32;
        let inp = &case["input"];
        let exp = &case["expected"];
        let got = WallpaperAdjust {
            zoom: inp["zoom"].as_f64().unwrap(),
            angle: inp["angle"].as_f64().unwrap(),
            cx: inp["cx"].as_f64().unwrap(),
            cy: inp["cy"].as_f64().unwrap(),
        }
        .clamped(iw, ih);
        assert!((got.zoom - exp["zoom"].as_f64().unwrap()).abs() < 1e-6);
        assert!((got.angle - exp["angle"].as_f64().unwrap()).abs() < 1e-6);
        assert!((got.cx - exp["cx"].as_f64().unwrap()).abs() < 1e-6);
        assert!((got.cy - exp["cy"].as_f64().unwrap()).abs() < 1e-6);
    }
}
