//! Golden Test Vector parity suite for `x783-core` against the Python reference implementation.

use std::path::PathBuf;

use jiff::civil::Date;
use serde_json::Value;
use x783_core::brightness::{self, entries_to_settings, parse_entries};
use x783_core::connectivity::{self as cx, BleProbeSnapshot, Channel, CloudHealth, CloudProblem};
use x783_core::csvlog;
use x783_core::history::{rolling_mean, with_gaps};
use x783_core::logsafe::LogRedactor;
use x783_core::night::{self, NightController, sample_duty_text, time_payload_for};
use x783_core::port_state::{PortTracker, format_duration, format_energy};
use x783_core::timezone::AppZone;
use x783_protocol::{PortIdentity, PortReading};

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

fn assert_approx(got: f64, exp: f64, eps: f64) {
    assert!(
        (got - exp).abs() <= eps,
        "float mismatch: got {got}, expected {exp} (diff {})",
        (got - exp).abs()
    );
}

#[test]
fn golden_port_state_parity() {
    let v = load_vectors();
    let ps = &v["port_state"];
    let c1 = PortIdentity::for_record(0);
    let reading = |volts, amps, watts, flag, proto| PortReading {
        identity: c1.clone(),
        volts,
        amps,
        watts,
        flag,
        extra_byte: Some(proto),
        raw: String::new(),
    };

    let mut tr = PortTracker::with_limits("C1", 10.0, 30.0, 600.0, 600.0);
    let steps = [
        (0.0, reading(20.0, 1.0, 20.0, 1, 5), false),
        (2.0, reading(20.0, 1.0, 20.0, 1, 5), false),
        (4.0, reading(20.0, 2.0, 40.0, 1, 5), false),
        (6.0, reading(20.0, 2.0, 40.0, 1, 5), true),
        (3606.0, reading(20.0, 1.5, 30.0, 1, 5), false),
        (3608.0, reading(20.0, 1.5, 30.0, 1, 5), false),
        (3610.0, reading(0.0, 0.0, 0.0, 0, 5), false),
        (3640.0, reading(0.0, 0.0, 0.0, 0, 5), false),
    ];
    let mut ended = None;
    for (t, r, pg) in steps {
        if let Some(s) = tr.update(t, &r) {
            ended = Some(s);
        }
        if pg {
            tr.mark_planned_gap();
        }
    }
    let s = ended.expect("session ended");
    let exp = &ps["planned_gap_session"];
    assert_eq!(s.start, exp["start"].as_f64().unwrap());
    assert_eq!(s.end, exp["end"].as_f64());
    assert_eq!(s.partial, exp["partial"].as_bool().unwrap());
    assert_approx(s.energy_wh, exp["energy_wh"].as_f64().unwrap(), 1e-12);
    assert_eq!(s.peak_w, exp["peak_w"].as_f64().unwrap());
    assert_approx(s.measured_s, exp["measured_s"].as_f64().unwrap(), 1e-12);
    assert_approx(s.unmeasured_s, exp["unmeasured_s"].as_f64().unwrap(), 1e-12);
    assert_approx(s.unobserved_s, exp["unobserved_s"].as_f64().unwrap(), 1e-12);
    assert_eq!(s.incomplete(), exp["incomplete"].as_bool().unwrap());
    assert_approx(
        s.average_w().unwrap(),
        exp["average_w"].as_f64().unwrap(),
        1e-9,
    );
    assert_eq!(s.end_reason, exp["end_reason"].as_str().unwrap());
    assert_eq!(s.energy_text(), exp["energy_text"].as_str().unwrap());

    // Low-resolution alternation sequence
    let mut tr_low = PortTracker::with_limits("C1", 10.0, 30.0, 600.0, 600.0);
    let mut low_states = Vec::new();
    for i in 0..6 {
        let a = if i % 2 == 0 { 0.1 } else { 0.0 };
        let w = if i % 2 == 0 { 0.5 } else { 0.0 };
        tr_low.update((i * 2) as f64, &reading(5.0, a, w, 1, 0));
        low_states.push(tr_low.state.as_ref().unwrap().key.as_str().to_string());
    }
    let exp_seq: Vec<&str> = ps["low_res_sequence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert_eq!(low_states, exp_seq);
    let ls = tr_low.session.as_ref().unwrap();
    let exp_ls = &ps["low_res_session"];
    assert_approx(ls.energy_wh, exp_ls["energy_wh"].as_f64().unwrap(), 1e-12);
    assert_approx(
        ls.resolution_wh,
        exp_ls["resolution_wh"].as_f64().unwrap(),
        1e-12,
    );
    assert_approx(ls.low_res_s, exp_ls["low_res_s"].as_f64().unwrap(), 1e-12);
    assert_eq!(ls.approximate(), exp_ls["approximate"].as_bool().unwrap());

    for (k, exp_str) in ps["durations"].as_object().unwrap() {
        let secs: f64 = k.parse().unwrap();
        assert_eq!(format_duration(secs), exp_str.as_str().unwrap());
    }
    for (k, exp_str) in ps["energies"].as_object().unwrap() {
        let wh: f64 = k.parse().unwrap();
        assert_eq!(format_energy(wh), exp_str.as_str().unwrap());
    }
}

#[test]
fn golden_history_parity() {
    let v = load_vectors();
    let h = &v["history"];
    let t: Vec<f64> = h["t"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
    let y: Vec<f64> = h["y"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
    let max_dt = h["max_dt"].as_f64().unwrap();
    let window_s = h["window_s"].as_f64().unwrap();

    let (gt, gy) = with_gaps(&t, &y, max_dt);
    let exp_gt: Vec<f64> = h["with_gaps_t"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_f64().unwrap())
        .collect();
    assert_eq!(gt, exp_gt);
    for (got, exp) in gy.iter().zip(h["with_gaps_y"].as_array().unwrap().iter()) {
        match exp.as_f64() {
            None => assert!(got.is_nan()),
            Some(ev) => assert_approx(*got, ev, 1e-12),
        }
    }

    let rm = rolling_mean(&gt, &gy, window_s, max_dt);
    for (got, exp) in rm.iter().zip(h["rolling_mean"].as_array().unwrap().iter()) {
        match exp.as_f64() {
            None => assert!(got.is_nan()),
            Some(ev) => assert_approx(*got, ev, 1e-12),
        }
    }
}

#[test]
fn golden_timezone_dst_matches_qt_qtimezone() {
    let v = load_vectors();
    let ts = &v["timezone_schedule"];

    for (zname, rows) in ts["dst_zones"].as_object().unwrap() {
        let z = AppZone::resolve(zname);
        assert!(z.valid, "zone {zname} must be valid");
        for row in rows.as_array().unwrap() {
            let d: Date = row["date"].as_str().unwrap().parse().unwrap();
            let minute = row["minute"].as_u64().unwrap() as u16;
            let inst = z.instant(d, minute);
            assert_eq!(
                inst,
                row["instant"].as_f64().unwrap(),
                "DST instant mismatch for {zname} {d} min={minute}"
            );
            let (loc, off) = time_payload_for(inst, &z);
            let loc_str = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                loc.year(),
                loc.month(),
                loc.day(),
                loc.hour(),
                loc.minute(),
                loc.second()
            );
            assert_eq!(loc_str, row["local"].as_str().unwrap());
            assert_eq!(off, row["utc_offset_minutes"].as_i64().unwrap() as i32);
        }
    }

    let raw = ts["raw_entries"].as_array().unwrap();
    let parsed = entries_to_settings(&parse_entries(raw));
    let expected: Vec<brightness::ScheduleEntrySetting> =
        serde_json::from_value(ts["parsed_entries"].clone()).unwrap();
    assert_eq!(parsed, expected);
}

#[test]
fn golden_night_window_and_text_parity() {
    let v = load_vectors();
    let nd = &v["night_display"];
    let z = AppZone::fixed(540, "UTC+09:00");
    let mut nc = NightController::new(z.clone());
    nc.configure(night::MODE_DARK, 22 * 60 + 30, 6 * 60 + 30, z.clone());

    for row in nd["window_checks"].as_array().unwrap() {
        let t = row["t"].as_f64().unwrap();
        let (is_night, nxt) = nc.window(t);
        assert_eq!(is_night, row["night"].as_bool().unwrap());
        assert_eq!(nxt, row["next"].as_f64().unwrap());
    }

    let sd = &nd["sample_duty"];
    assert_eq!(
        sample_duty_text(10, 22 * 60 + 30, 6 * 60 + 30),
        sd["10_2230_0630"].as_str().unwrap()
    );
    assert_eq!(
        sample_duty_text(15, 23 * 60 + 30, 6 * 60 + 30),
        sd["15_2330_0630"].as_str().unwrap()
    );
    assert_eq!(
        sample_duty_text(30, 0, 0),
        sd["30_0000_0000"].as_str().unwrap()
    );

    let mut nc_clk = NightController::new(z.clone());
    nc_clk.configure(night::MODE_CLOCK, 22 * 60 + 30, 6 * 60 + 30, z.clone());
    let t_night = z.instant("2026-06-20".parse().unwrap(), 23 * 60);
    let t_day = z.instant("2026-06-20".parse().unwrap(), 14 * 60);
    // The same text as Python except for the name: the mode dims nothing, so it is not called "Dim clock" here
    let renamed = |key: &str| nd[key].as_str().unwrap().replace("Dim clock", "Clock only");
    assert_eq!(nc_clk.clock_note(false, t_night), renamed("clock_note_night"));
    assert_eq!(nc_clk.clock_note(false, t_day), renamed("clock_note_day"));
}

#[test]
fn golden_connectivity_logsafe_and_csv_parity() {
    let v = load_vectors();
    let clc = &v["connectivity_logsafe_csv"];
    let conn = &clc["connectivity"];
    let now = 1_760_000_000.0;

    let c_quiet = cx::cloud_channel(
        true,
        "Connected",
        Some(&CloudHealth {
            quiet: true,
            last_answer: Some(now - 15.0),
            ..Default::default()
        }),
        now,
        40.0,
    );
    assert_eq!(c_quiet.state, conn["cloud_quiet"]["state"].as_str().unwrap());
    assert_eq!(
        c_quiet.detail,
        conn["cloud_quiet"]["detail"].as_str().unwrap()
    );
    assert_eq!(c_quiet.tone(), conn["cloud_quiet"]["tone"].as_str().unwrap());

    let c_offline = cx::cloud_channel(
        true,
        "Connected",
        Some(&CloudHealth {
            problem: Some(CloudProblem {
                kind: cx::P_OFFLINE.into(),
                since: None,
            }),
            ..Default::default()
        }),
        now,
        40.0,
    );
    assert_eq!(
        c_offline.state,
        conn["cloud_offline"]["state"].as_str().unwrap()
    );
    assert_eq!(
        c_offline.detail,
        conn["cloud_offline"]["detail"].as_str().unwrap()
    );

    let c_dns = cx::cloud_channel(
        true,
        "Reconnecting",
        Some(&CloudHealth {
            problem: Some(CloudProblem {
                kind: cx::P_DNS.into(),
                since: None,
            }),
            ..Default::default()
        }),
        now,
        40.0,
    );
    assert_eq!(c_dns.state, conn["cloud_dns"]["state"].as_str().unwrap());
    assert_eq!(c_dns.detail, conn["cloud_dns"]["detail"].as_str().unwrap());

    let i_dns_online = cx::internet_channel(
        cx::WIN_ONLINE,
        true,
        Some(&CloudHealth {
            problem: Some(CloudProblem {
                kind: cx::P_DNS.into(),
                since: Some(now - 10.0),
            }),
            ..Default::default()
        }),
        now,
    );
    assert_eq!(
        i_dns_online.state,
        conn["internet_dns_online"]["state"].as_str().unwrap()
    );
    assert_eq!(
        i_dns_online.detail,
        conn["internet_dns_online"]["detail"].as_str().unwrap()
    );

    let b_not_detected = cx::bluetooth_channel(
        true,
        "Connected",
        "",
        Some(&BleProbeSnapshot {
            outcome: "not_found".into(),
            finished: now - 20.0,
            seen_at: None,
            rssi: None,
            window_s: 8.0,
            others_heard: 3,
            detail: String::new(),
        }),
        false,
        now,
        true,
    );
    assert_eq!(
        cx::explain_outage(&c_dns, &i_dns_online, &b_not_detected),
        conn["explain_dns"].as_str().unwrap()
    );
    assert_eq!(
        cx::explain_outage(&c_offline, &Channel::new(cx::AVAILABLE, ""), &b_not_detected),
        conn["explain_offline"].as_str().unwrap()
    );

    for (k, exp) in conn["ago_samples"].as_object().unwrap() {
        let s: f64 = k.parse().unwrap();
        assert_eq!(cx::ago(s), exp.as_str().unwrap());
    }

    // Logsafe parity
    let ls = &clc["logsafe"];
    let redactor = LogRedactor::new();
    for (val, label) in ls["remembered"].as_object().unwrap() {
        redactor.remember(val, label.as_str().unwrap());
    }
    assert_eq!(
        redactor.scrub(ls["input"].as_str().unwrap()),
        ls["scrubbed"].as_str().unwrap()
    );

    // CSV header & legacy alias parity
    let exp_header: Vec<&str> = clc["csv_header"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert_eq!(csvlog::header(None), exp_header);
    let legacy_got: Vec<String> = ["timestamp", "R3_V", "R4_A", "R5_W", "R7_flag", "raw_frame"]
        .into_iter()
        .map(csvlog::normalize_column)
        .collect();
    let legacy_exp: Vec<&str> = clc["csv_legacy_normalized"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert_eq!(legacy_got, legacy_exp);
}
