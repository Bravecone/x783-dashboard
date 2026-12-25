//! Native Rust protocol codec and safety allow-lists for the UGREEN Nexode Pro 300W (X783).
//!
//! Authoritative behavioural reference:
//! - `scripts/ugreen_bt/x783.py`
//! - `desktop/x783_dashboard/protocol.py`
//! - `desktop/x783_dashboard/advert.py`
//! - `desktop/x783_dashboard/discovery.py`

pub mod advert;
pub mod commands;
pub mod crc;
pub mod discovery;
pub mod error;
pub mod frame;
pub mod ports;
pub mod state;

pub use advert::{AdvEvent, AdvState, AdvTracker, Identity, UgreenAdvert};
pub use commands::{
    ALL_PRIORITY_MASKS, ALLOWED_QUERIES, APPEARANCE_WRITES_VALIDATED, BRIGHTNESS_APP_LEVELS,
    BRIGHTNESS_NOT_VALIDATED, BRIGHTNESS_VALIDATED_LEVELS, CLOCK_SYNC_CONFIRMED,
    DISPLAY_SETTINGS_VALIDATED, FACTORY_RESET_ACK_TIMEOUT_S, FACTORY_RESET_FRAME,
    NETWORK_RESET_COMMAND, NOTIFY_BRIGHTNESS_CHANGE, NOTIFY_PIC_STATUS, OBSERVED_MODE_ACK,
    PRIORITY_AWAITING_CAPTURE, PRIORITY_MAX_SELECTION, PRIORITY_PORTS, SET_BRIGHTNESS,
    SET_CHARGING_MODE, SET_FACTORY_RESET, SET_SCREENSAVER, SET_SLEEP_TIME, SET_TIME,
    SLEEP_TIME_APP_VALUES, TIME_INIT_VALIDATED, TimePayload, ack_status,
    brightness_ack_status, brightness_control_available, build_allowed_query,
    build_brightness_frame, build_factory_reset_frame, build_mode_block, build_screensaver_frame,
    build_set_mode_frame, build_sleep_time_frame, build_time_frame, build_time_init_frame,
    check_screensaver_change, decode_time_payload, parse_brightness_notify, parse_pic_status,
    priority_enabled, priority_label, priority_mask, priority_ports, set_ack_status, time_payload,
    time_payload_offset_s,
};
pub use crc::crc16_modbus;
pub use discovery::{DeviceIdentitySummary, DeviceKind, DiscoveryCollector, FoundDevice};
pub use error::ProtocolError;
pub use frame::{
    BLE_ADV_NAME, BLE_CHAR_UUID, BLE_SERVICE_UUID, Frame, Reassembler, SOF_NOTIFY, SOF_QUERY,
    SOF_SET, build_frame, build_raw_query, parse_frame,
};
pub use ports::{
    EXPECTED_PORT_DATA_LEN, HandshakeEvidenceLevel, MIN_PORT_DATA_LEN, N_PORTS, N_USB_PORTS,
    NOMINAL_MAX_WATTS, PORT_MAP_SUMMARY, PortIdentity, PortRating, PortRawState, PortReading,
    PortSnapshot, QUERY_PORTS, RATING_SOURCE, UNITS_VERIFIED_AGAINST, handshake_evidence_level,
    handshake_observation, handshake_protocol_name, parse_port_frame, port_identities, port_rating,
};
pub use state::{
    DecodedModeBlock, MODE_BLOCK_LEN, NO_WALLPAPER, QUERY_STATE, SCREENSAVER_END,
    SCREENSAVER_START, ScreensaverConfig, StateSnapshot, WALLPAPER_LIST_OFFSET, clock_style_label,
    decode_mode_block, diff_state_readback, format_readback_mismatch, mode_label, mode_name,
    parse_screensaver, parse_state_frame, time_format_label, valid_wallpaper_id, wallpaper_id,
};

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use std::collections::BTreeMap;

    const BLE_C1_34W_HEX: &str = "aa06003f00c90011015501000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000500000000000001ea";

    #[test]
    fn crc_and_authorized_queries() {
        assert_eq!(
            hex::encode_upper(build_allowed_query(0x06).unwrap()),
            "AA060001003D00"
        );
        assert_eq!(
            hex::encode_upper(build_allowed_query(0x01).unwrap()),
            "AA010001003C74"
        );
        for cmd in [0x00, 0x02, 0x04, 0x08, 0x11] {
            assert!(matches!(
                build_allowed_query(cmd),
                Err(ProtocolError::NotAuthorized(_))
            ));
        }
    }

    #[test]
    fn parse_real_ble_port_frame_and_reassembly() {
        let raw = hex::decode(BLE_C1_34W_HEX).unwrap();
        let frame = parse_frame(&raw).unwrap();
        assert!(frame.crc_ok);
        let snap = parse_port_frame(&frame, 1.0).unwrap();
        assert_eq!(snap.ports.len(), 8);
        assert!(snap.warnings.is_empty());
        assert_eq!(snap.total_watts, 34.1);
        let c1 = &snap.ports[0];
        assert_eq!(c1.identity.label, "USB-C1");
        assert_eq!((c1.volts, c1.amps, c1.watts, c1.flag), (20.1, 1.7, 34.1, 1));
        assert_eq!(c1.state(), PortRawState::Active);
        assert_eq!(c1.extra_byte, Some(5));
        assert_eq!(c1.protocol_name().as_deref(), Some("PD"));
        assert_eq!(snap.ports[7].extra_byte, None);

        // Reassemble with leading junk and 20-byte ATT MTU chunks
        let mut r = Reassembler::new();
        let mut stream = vec![0xDE, 0xAD, 0xBE, 0xEF];
        stream.extend_from_slice(&raw);
        let mut out = Vec::new();
        for chunk in stream.chunks(20) {
            out.extend(r.feed(chunk));
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].raw, raw);
        assert_eq!(r.bytes_discarded(), 4);

        // Real captured AA 01 state frame (Thermal-Safe, MCU 58, brightness 60, sleep 5, 6 stored wallpapers)
        let state_hex = format!(
            "AA010056003A3C0501{}01010046434134424406423136413535343942363631433431303733314434353145333146323037464341344244473D",
            "00".repeat(35)
        );
        let sf = parse_frame(&hex::decode(state_hex).unwrap()).unwrap();
        assert!(sf.crc_ok);
        let st = parse_state_frame(&sf, 2.0).unwrap();
        assert_eq!(st.mcu_version, Some(58));
        assert_eq!(st.brightness, Some(60));
        assert_eq!(st.sleep_time, Some(5));
        assert_eq!(st.mode_code, 1);
        assert_eq!(st.mode_label, "Thermal-Safe");
        let sc = st.screensaver.unwrap();
        assert!(sc.enabled && sc.time_24h && sc.clock_style == 0);
        assert_eq!(sc.wallpaper, "FCA4BD");
        assert_eq!(sc.stored.len(), 6);
    }

    #[test]
    fn mode_allowlist_and_exact_crc() {
        assert_eq!(
            hex::encode_upper(build_set_mode_frame(0x00, None).unwrap()),
            format!("1104002400{}915A", "00".repeat(35))
        );
        assert_eq!(
            hex::encode_upper(build_set_mode_frame(0x01, None).unwrap()),
            format!("1104002401{}5087", "00".repeat(35))
        );
        assert_eq!(
            hex::encode_upper(build_set_mode_frame(0x03, Some(0x01)).unwrap()),
            format!("110400240301{}FDBC", "00".repeat(34))
        );
        assert_eq!(
            hex::encode_upper(build_set_mode_frame(0x03, Some(0x05)).unwrap()),
            format!("110400240305{}487C", "00".repeat(34))
        );
        // Uncaptured Priority masks and DC Turbo / Custom must be refused
        for mask in [0x00, 0x02, 0x03, 0x04, 0x06, 0x07, 0x08] {
            assert!(build_set_mode_frame(0x03, Some(mask)).is_err());
        }
        assert!(build_set_mode_frame(0x02, None).is_err());
        assert!(build_set_mode_frame(0x04, None).is_err());
    }

    #[test]
    fn brightness_timer_screensaver_and_clock_gates() {
        for lvl in [20, 40, 60, 80, 100] {
            assert_eq!(build_brightness_frame(lvl, false).unwrap().len(), 7);
        }
        for bad in [0, 10, 50, 99, 101] {
            assert!(build_brightness_frame(bad, false).is_err());
        }
        for mins in [0, 1, 5, 10, 30] {
            assert!(build_sleep_time_frame(mins, false).is_ok());
        }
        assert!(build_sleep_time_frame(2, false).is_err());

        // Daily clock sync stays locked; connection-time clock init is allowed
        let dt = date(2026, 6, 20).at(1, 4, 21, 0);
        const { assert!(!CLOCK_SYNC_CONFIRMED) };
        assert!(build_time_frame(dt, 540, false).is_err());
        let init = build_time_init_frame(dt, 540).unwrap();
        let parsed = parse_frame(&init).unwrap();
        assert_eq!(hex::encode_upper(&parsed.data), "150401061406010900");
        assert_eq!(
            hex::encode_upper(build_factory_reset_frame().unwrap()),
            FACTORY_RESET_FRAME
        );
    }

    #[test]
    fn time_payload_roundtrip_and_validation() {
        let payload = hex::decode("150401061406010900").unwrap();
        let p = decode_time_payload(&payload).unwrap();
        assert_eq!(
            (p.hour, p.minute, p.second, p.weekday, p.day, p.month, p.utc_offset_minutes),
            (1, 4, 21, 6, 20, 6, 540)
        );
        // 2026-06-20 01:04:21 UTC+9 == 2026-06-19 16:04:21 UTC
        let expected = jiff::tz::Offset::UTC
            .to_timestamp(jiff::civil::date(2026, 6, 19).at(16, 4, 21, 0))
            .unwrap()
            .as_second() as f64;
        assert_eq!(p.utc_epoch(2026).unwrap(), expected);

        // Leap day fails on non-leap year
        let leap = time_payload(date(2028, 2, 29).at(12, 0, 0, 0), 60);
        assert!(decode_time_payload(&leap).unwrap().utc_epoch(2028).is_ok());
        assert!(decode_time_payload(&leap).unwrap().utc_epoch(2027).is_err());
    }

    #[test]
    fn advert_and_discovery_deduplication() {
        let mut mfr = BTreeMap::new();
        mfr.insert(
            advert::UGREEN_CID_LE,
            hex::decode("0101030002aabbccddeeff0000000000").unwrap(),
        );
        let mut col = DiscoveryCollector::new();
        col.add("7A:00:00:00:00:01", None, Some(-70), &[], &mfr, 2.0);
        col.add("7A:00:00:00:00:02", None, Some(-60), &[], &mfr, 3.0);
        let devs = col.devices();
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].kind, DeviceKind::X783);
        assert_eq!(devs[0].key, "AA:BB:CC:DD:EE:FF");
        assert_eq!(devs[0].address, "7A:00:00:00:00:02");
        assert_eq!(devs[0].best_rssi, Some(-60));
        assert_eq!(col.preselect().unwrap().key, "AA:BB:CC:DD:EE:FF");
    }
}
