//! Golden Test Vector parity suite for `x783-protocol` against the Python reference implementation.

use std::collections::BTreeMap;
use std::path::PathBuf;

use jiff::civil::date;
use serde_json::Value;
use x783_protocol::*;

fn load_vectors() -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("golden")
        .join("r1_vectors.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    serde_json::from_str(&raw).expect("valid golden JSON")
}

#[test]
fn golden_queries_and_modes_match_official_captures() {
    let v = load_vectors();
    let p = &v["protocol"];

    assert_eq!(
        hex::encode_upper(build_allowed_query(0x01).unwrap()),
        p["queries"]["01"].as_str().unwrap()
    );
    assert_eq!(
        hex::encode_upper(build_allowed_query(0x06).unwrap()),
        p["queries"]["06"].as_str().unwrap()
    );

    let adaptive = hex::encode_upper(build_set_mode_frame(0x00, None).unwrap());
    let thermal = hex::encode_upper(build_set_mode_frame(0x01, None).unwrap());
    let prio_c1 = hex::encode_upper(build_set_mode_frame(0x03, Some(0x01)).unwrap());
    let prio_c1_c3 = hex::encode_upper(build_set_mode_frame(0x03, Some(0x05)).unwrap());

    assert_eq!(adaptive, p["modes"]["adaptive"].as_str().unwrap());
    assert_eq!(thermal, p["modes"]["thermal_safe"].as_str().unwrap());
    assert_eq!(prio_c1, p["modes"]["priority_c1"].as_str().unwrap());
    assert_eq!(prio_c1_c3, p["modes"]["priority_c1_c3"].as_str().unwrap());

    let official_1104: Vec<&str> = p["official_1104"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert_eq!(
        official_1104,
        vec![adaptive.as_str(), thermal.as_str(), prio_c1.as_str(), prio_c1_c3.as_str()]
    );
}

#[test]
fn golden_clock_frames_and_time_roundtrips() {
    let v = load_vectors();
    let p = &v["protocol"];

    for item in p["clock_frames"].as_array().unwrap() {
        let raw = hex::decode(item["frame_hex"].as_str().unwrap()).unwrap();
        let fr = parse_frame(&raw).unwrap();
        assert_eq!(fr.crc_ok, item["crc_ok"].as_bool().unwrap());
        let tp = decode_time_payload(&fr.data).unwrap();
        assert_eq!(tp.second, item["second"].as_u64().unwrap() as u8);
        assert_eq!(tp.minute, item["minute"].as_u64().unwrap() as u8);
        assert_eq!(tp.hour, item["hour"].as_u64().unwrap() as u8);
        assert_eq!(tp.weekday, item["weekday"].as_u64().unwrap() as u8);
        assert_eq!(tp.day, item["day"].as_u64().unwrap() as u8);
        assert_eq!(tp.month, item["month"].as_u64().unwrap() as u8);
        assert_eq!(
            tp.utc_offset_minutes,
            item["utc_offset_minutes"].as_i64().unwrap() as i32
        );
        assert_eq!(
            tp.utc_epoch(2026).unwrap(),
            item["utc_epoch_2026"].as_f64().unwrap()
        );
    }

    for item in p["time_roundtrips"].as_array().unwrap() {
        let y = item["year"].as_i64().unwrap() as i16;
        let mo = item["month"].as_i64().unwrap() as i8;
        let d = item["day"].as_i64().unwrap() as i8;
        let h = item["hour"].as_i64().unwrap() as i8;
        let mi = item["minute"].as_i64().unwrap() as i8;
        let s = item["second"].as_i64().unwrap() as i8;
        let off = item["utc_offset_minutes"].as_i64().unwrap() as i32;
        let local = date(y, mo, d).at(h, mi, s, 0);

        let payload = time_payload(local, off);
        assert_eq!(
            hex::encode_upper(payload),
            item["payload_hex"].as_str().unwrap()
        );
        let frame = build_time_init_frame(local, off).unwrap();
        assert_eq!(hex::encode_upper(frame), item["frame_hex"].as_str().unwrap());
        let decoded = decode_time_payload(&payload).unwrap();
        assert_eq!(decoded.utc_epoch(y).unwrap(), item["utc_epoch"].as_f64().unwrap());
    }
}

#[test]
fn golden_port_and_state_frames() {
    let v = load_vectors();
    let p = &v["protocol"];

    for item in p["port_frames"].as_array().unwrap() {
        let raw = hex::decode(item["frame_hex"].as_str().unwrap()).unwrap();
        let fr = parse_frame(&raw).unwrap();
        let snap = parse_port_frame(&fr, 100.0).unwrap();
        assert_eq!(snap.total_watts, item["total_watts"].as_f64().unwrap());
        let expected_warnings: Vec<&str> = item["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w.as_str().unwrap())
            .collect();
        assert_eq!(snap.warnings, expected_warnings);
        let exp_ports = item["ports"].as_array().unwrap();
        assert_eq!(snap.ports.len(), exp_ports.len());
        for (got, exp) in snap.ports.iter().zip(exp_ports.iter()) {
            assert_eq!(got.identity.record, exp["record"].as_u64().unwrap() as usize);
            assert_eq!(got.identity.short, exp["short"].as_str().unwrap());
            assert_eq!(got.volts, exp["volts"].as_f64().unwrap());
            assert_eq!(got.amps, exp["amps"].as_f64().unwrap());
            assert_eq!(got.watts, exp["watts"].as_f64().unwrap());
            assert_eq!(got.flag, exp["flag"].as_u64().unwrap() as u8);
            assert_eq!(
                got.extra_byte,
                exp["extra_byte"].as_u64().map(|x| x as u8)
            );
            assert_eq!(got.state().as_str(), exp["state"].as_str().unwrap());
            assert_eq!(
                got.protocol_name().as_deref(),
                exp["protocol_name"].as_str()
            );
        }
    }

    for item in p["state_frames"].as_array().unwrap() {
        let raw = hex::decode(item["frame_hex"].as_str().unwrap()).unwrap();
        let fr = parse_frame(&raw).unwrap();
        let st = parse_state_frame(&fr, 200.0).unwrap();
        assert_eq!(st.mcu_version, item["mcu_version"].as_u64().map(|x| x as u16));
        assert_eq!(st.brightness, item["brightness"].as_u64().map(|x| x as u8));
        assert_eq!(st.sleep_time, item["sleep_time"].as_u64().map(|x| x as u8));
        assert_eq!(st.mode_code, item["mode_code"].as_u64().unwrap() as u8);
        assert_eq!(st.mode_label, item["mode_label"].as_str().unwrap());
        assert_eq!(st.mode_detail, item["mode_detail"].as_str().unwrap());
        let exp_sc = &item["screensaver"];
        let got_sc = st.screensaver.as_ref().unwrap();
        assert_eq!(got_sc.enabled, exp_sc["enabled"].as_bool().unwrap());
        assert_eq!(got_sc.time_24h, exp_sc["time_24h"].as_bool().unwrap());
        assert_eq!(got_sc.clock_style, exp_sc["clock_style"].as_u64().unwrap() as u8);
        assert_eq!(got_sc.wallpaper, exp_sc["wallpaper"].as_str().unwrap());
        let exp_stored: Vec<&str> = exp_sc["stored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert_eq!(got_sc.stored, exp_stored);
        assert_eq!(
            hex::encode_upper(got_sc.block().unwrap()),
            exp_sc["block_hex"].as_str().unwrap()
        );
    }
}

#[test]
fn golden_display_factory_reset_and_advert_frames() {
    let v = load_vectors();
    let p = &v["protocol"];

    for (k, exp) in p["brightness_frames"].as_object().unwrap() {
        let lvl: u8 = k.parse().unwrap();
        assert_eq!(
            hex::encode_upper(build_brightness_frame(lvl, false).unwrap()),
            exp.as_str().unwrap()
        );
    }
    for (k, exp) in p["sleep_frames"].as_object().unwrap() {
        let mins: u8 = k.parse().unwrap();
        assert_eq!(
            hex::encode_upper(build_sleep_time_frame(mins, false).unwrap()),
            exp.as_str().unwrap()
        );
    }
    let sc_block = ScreensaverConfig {
        enabled: true,
        time_24h: true,
        clock_style: 0,
        wallpaper: "1D451E".into(),
        stored: Vec::new(),
    }
    .block()
    .unwrap();
    assert_eq!(
        hex::encode_upper(build_screensaver_frame(&sc_block, false).unwrap()),
        p["screensaver_frame"].as_str().unwrap()
    );
    assert_eq!(
        hex::encode_upper(build_factory_reset_frame().unwrap()),
        p["factory_reset_frame"].as_str().unwrap()
    );

    let adv_v = &p["advert"];
    let mut mfr = BTreeMap::new();
    mfr.insert(
        advert::UGREEN_CID_LE,
        hex::decode(adv_v["mfr_hex"].as_str().unwrap()).unwrap(),
    );
    let dec = advert::decode_manufacturer(&mfr).unwrap();
    assert_eq!(
        dec.product_id_hex(),
        adv_v["decoded"]["product_id"].as_str().unwrap()
    );
    assert_eq!(dec.mac.as_deref(), adv_v["decoded"]["mac"].as_str());
    assert_eq!(
        dec.requires_encryption(),
        adv_v["decoded"]["requires_encryption"].as_bool()
    );
    assert_eq!(dec.supports_ctkd(), adv_v["decoded"]["supports_ctkd"].as_bool());
    assert_eq!(dec.supports_spp(), adv_v["decoded"]["supports_spp"].as_bool());
    assert_eq!(
        dec.device_status(),
        adv_v["decoded"]["device_status"].as_str()
    );

    let ident = advert::identify("7A:00:00:00:00:01", None, &[], &mfr, "C0:FF:EE:12:34:56");
    assert_eq!(ident.is_target, adv_v["identify_is_target"].as_bool().unwrap());
    let exp_reasons: Vec<&str> = adv_v["identify_reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap())
        .collect();
    assert_eq!(ident.reasons, exp_reasons);
}
