//! `AA 06` port power telemetry models, port identities, static ratings, and handshake-protocol evidence.

use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;
use crate::frame::{Frame, SOF_QUERY};

pub const QUERY_PORTS: u8 = 0x06;
pub const N_PORTS: usize = 8;
pub const N_USB_PORTS: usize = 7;
pub const MIN_PORT_DATA_LEN: usize = 56;
pub const EXPECTED_PORT_DATA_LEN: usize = 63;
pub const NOMINAL_MAX_WATTS: f64 = 300.0;
pub const UNITS_VERIFIED_AGAINST: &str =
    "UGREEN app display, 3 samples; charger screen not yet compared";
pub const PORT_MAP_SUMMARY: &str =
    "Records 0-5 = USB-C1..C6, 6 = USB-A (confirmed); 7 = DC Output (unverified)";
pub const RATING_SOURCE: &str = "UGREEN app model data (static rating, not a live allocation)";

/// Static identity of one physical port record in `AA 06`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortIdentity {
    pub record: usize,
    pub label: String,
    pub short: String,
    pub confirmed: bool,
    pub note: String,
}

impl PortIdentity {
    pub fn for_record(record: usize) -> Self {
        match record {
            0 => Self {
                record: 0,
                label: "USB-C1".into(),
                short: "C1".into(),
                confirmed: true,
                note: "Confirmed: BLE capture and app session".into(),
            },
            1 => Self {
                record: 1,
                label: "USB-C2".into(),
                short: "C2".into(),
                confirmed: true,
                note: "Confirmed: load moved C1 -> C2 (BLE + app session)".into(),
            },
            2 => Self {
                record: 2,
                label: "USB-C3".into(),
                short: "C3".into(),
                confirmed: true,
                note: "Confirmed: load moved to C3, app screen matched".into(),
            },
            3 => Self {
                record: 3,
                label: "USB-C4".into(),
                short: "C4".into(),
                confirmed: true,
                note: "Confirmed: load on C4 only, readings on record 3"
                    .into(),
            },
            4 => Self {
                record: 4,
                label: "USB-C5".into(),
                short: "C5".into(),
                confirmed: true,
                note: "Confirmed: load on C5 only, readings on record 4"
                    .into(),
            },
            5 => Self {
                record: 5,
                label: "USB-C6".into(),
                short: "C6".into(),
                confirmed: true,
                note: "Confirmed: load on C6 only, readings on record 5"
                    .into(),
            },
            6 => Self {
                record: 6,
                label: "USB-A".into(),
                short: "A".into(),
                confirmed: true,
                note: "Confirmed: headset on USB-A, app showed 5.1 V / 0.4 A / 1.5 W".into(),
            },
            7 => Self {
                record: 7,
                label: "DC Output".into(),
                short: "DC".into(),
                confirmed: false,
                note: "Unverified: no compatible DC cable to test; record 7 has never been active"
                    .into(),
            },
            other => Self {
                record: other,
                label: format!("Record {other}"),
                short: format!("R{other}"),
                confirmed: false,
                note: "unknown".into(),
            },
        }
    }
}

/// The 8 known X783 port identities in record order (`C1..C6, A, DC`).
pub fn port_identities() -> Vec<PortIdentity> {
    (0..N_PORTS).map(PortIdentity::for_record).collect()
}

/// Static port rating from the UGREEN app model table (not a live allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortRating {
    pub watts: Option<u16>,
    pub shared_group: Option<&'static str>,
}

/// Return static rating for a port short name (`C1`..`C6`, `A`, `DC`).
pub fn port_rating(short: &str) -> PortRating {
    match short {
        "C1" | "C2" | "C3" => PortRating {
            watts: Some(140),
            shared_group: None,
        },
        "C4" | "C5" => PortRating {
            watts: Some(100),
            shared_group: None,
        },
        "C6" | "A" => PortRating {
            watts: Some(30),
            shared_group: Some("C6+A"),
        },
        _ => PortRating {
            watts: None,
            shared_group: None,
        },
    }
}

/// Evidence level for a negotiated charging-protocol code in `AA 06 DATA[56..63]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandshakeEvidenceLevel {
    Verified,
    Observed,
    App,
    Unmapped,
}

impl HandshakeEvidenceLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Observed => "observed",
            Self::App => "app",
            Self::Unmapped => "unmapped",
        }
    }
}

/// Official app mapping for `AA 06 DATA[56 + i]` handshake protocol codes.
pub const fn handshake_protocol_name(code: u8) -> Option<&'static str> {
    match code {
        0 => Some("None"),
        1 => Some("QC"),
        2 => Some("AFC"),
        3 => Some("FCP"),
        4 => Some("UFCS"),
        5 => Some("PD"),
        6 => Some("PPS"),
        7 => Some("AVS"),
        _ => None,
    }
}

/// Live observations on the reference X783 unit (codes `0x00`, `0x01`, `0x05`, `0x06`).
pub const fn handshake_observation(code: u8) -> Option<&'static str> {
    match code {
        0x00 => Some("5 V loads without a fast-charge protocol"),
        0x01 => Some(
            "USB-C1, load at 6.1-7.1 V; USB-C2, load at 9.0 V",
        ),
        0x05 => Some("20 V and 5 V USB-PD loads on USB-C ports"),
        0x06 => Some("USB-C1, load at 8.4-9.2 V in 0.1 V steps"),
        _ => None,
    }
}

/// Evidence level for a handshake protocol byte.
pub const fn handshake_evidence_level(code: u8) -> HandshakeEvidenceLevel {
    if handshake_protocol_name(code).is_none() {
        return HandshakeEvidenceLevel::Unmapped;
    }
    if handshake_observation(code).is_some() {
        return HandshakeEvidenceLevel::Observed;
    }
    HandshakeEvidenceLevel::App
}

/// Low-level electrical port state directly from `AA 06`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortRawState {
    Active,
    Enabled,
    Off,
}

impl PortRawState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Enabled => "enabled",
            Self::Off => "off",
        }
    }
}

/// One port's decoded reading from an `AA 06` frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortReading {
    pub identity: PortIdentity,
    pub volts: f64,
    pub amps: f64,
    pub watts: f64,
    pub flag: u8,
    /// Handshake-protocol byte `DATA[56 + record]` (`None` for DC record 7 or short 56-byte frames).
    pub extra_byte: Option<u8>,
    pub raw: String,
}

impl PortReading {
    pub const fn protocol_code(&self) -> Option<u8> {
        self.extra_byte
    }

    pub fn protocol_name(&self) -> Option<String> {
        let code = self.extra_byte?;
        Some(match handshake_protocol_name(code) {
            Some(name) => name.to_string(),
            None => format!("Unknown (0x{code:02X})"),
        })
    }

    pub fn protocol_evidence(&self) -> String {
        let Some(code) = self.extra_byte else {
            return "no protocol byte for this port".into();
        };
        match handshake_evidence_level(code) {
            HandshakeEvidenceLevel::Unmapped => "code not in the app's protocol table".into(),
            HandshakeEvidenceLevel::Verified => "app mapping; protocol independently verified".into(),
            HandshakeEvidenceLevel::Observed => format!(
                "app mapping; code observed on this charger: {}; protocol not independently verified",
                handshake_observation(code).unwrap_or_default()
            ),
            HandshakeEvidenceLevel::App => {
                "app mapping; code not yet observed on this charger".into()
            }
        }
    }

    pub fn rating(&self) -> PortRating {
        port_rating(&self.identity.short)
    }

    /// `'active'` = measurable output, `'enabled'` = flag set but 0 power, `'off'` = flag 0 & 0 power.
    pub fn state(&self) -> PortRawState {
        if self.watts > 0.0 || self.amps > 0.0 {
            PortRawState::Active
        } else if self.flag != 0 {
            PortRawState::Enabled
        } else {
            PortRawState::Off
        }
    }
}

/// Complete decoded `AA 06` port-power snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortSnapshot {
    pub timestamp: f64,
    pub ports: Vec<PortReading>,
    pub total_watts: f64,
    pub raw_frame: String,
    pub warnings: Vec<String>,
}

/// Parse an `AA 06` port-power response frame into a [`PortSnapshot`].
pub fn parse_port_frame(frame: &Frame, timestamp: f64) -> Result<PortSnapshot, ProtocolError> {
    if !frame.crc_ok {
        return Err(ProtocolError::InvalidFrame("CRC mismatch".into()));
    }
    if frame.sof != SOF_QUERY || frame.cmd != QUERY_PORTS {
        return Err(ProtocolError::InvalidFrame(format!(
            "not a port-power reply ({:02X} {:02X})",
            frame.sof, frame.cmd
        )));
    }
    let n = frame.data.len();
    if n < MIN_PORT_DATA_LEN {
        return Err(ProtocolError::InvalidFrame(format!(
            "port-power payload too short ({n} bytes, need {MIN_PORT_DATA_LEN})"
        )));
    }
    let mut warnings = Vec::new();
    if n != EXPECTED_PORT_DATA_LEN {
        warnings.push(format!("unexpected payload length {n} (expected 63)"));
    }

    let proto = if n >= 56 + N_USB_PORTS {
        &frame.data[56..56 + N_USB_PORTS]
    } else {
        &[]
    };

    let count = N_PORTS.min(n / 7);
    let mut ports = Vec::with_capacity(count);
    let mut sum_watts = 0.0f64;

    for i in 0..count {
        let r = &frame.data[7 * i..7 * i + 7];
        let v_raw = u16::from_be_bytes([r[0], r[1]]);
        let a_raw = u16::from_be_bytes([r[2], r[3]]);
        let w_raw = u16::from_be_bytes([r[4], r[5]]);
        let flag = r[6];
        let ident = PortIdentity::for_record(i);
        let watts = (w_raw as f64) / 10.0;
        sum_watts += watts;

        if flag != 0 && flag != 1 {
            warnings.push(format!("{}: unknown flag value {flag}", ident.label));
        }
        ports.push(PortReading {
            identity: ident,
            volts: (v_raw as f64) / 10.0,
            amps: (a_raw as f64) / 10.0,
            watts,
            flag,
            extra_byte: proto.get(i).copied(),
            raw: hex::encode(r),
        });
    }

    let total_watts = (sum_watts * 10.0).round() / 10.0;
    Ok(PortSnapshot {
        timestamp,
        ports,
        total_watts,
        raw_frame: frame.raw_hex(),
        warnings,
    })
}
