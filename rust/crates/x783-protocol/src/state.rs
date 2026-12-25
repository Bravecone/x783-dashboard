//! `AA 01` charger state models, screensaver configuration, and read-back diff helpers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;
use crate::frame::{Frame, SOF_QUERY};

pub const QUERY_STATE: u8 = 0x01;
pub const MODE_BLOCK_LEN: usize = 36;
pub const SCREENSAVER_START: usize = 40;
pub const SCREENSAVER_END: usize = 49;
pub const WALLPAPER_LIST_OFFSET: usize = 49;
pub const NO_WALLPAPER: &str = "FFFFFF";

/// Human-readable label for a charging mode code (`AA 01 DATA[4]` / `11 04 DATA[0]`).
pub fn mode_label(code: u8) -> String {
    match code {
        0 => "Adaptive".into(),
        1 => "Thermal-Safe".into(),
        2 => "DC Turbo".into(),
        3 => "Priority".into(),
        4 => "Custom".into(),
        other => format!("Unknown (0x{other:02X})"),
    }
}

/// Official app mode description (`x783.mode_name`).
pub fn mode_name(code: u8) -> String {
    match code {
        0x00 => "Adaptive Power (standard)".into(),
        0x01 => "Thermal-safe Charging (energy-saving)".into(),
        0x02 => "DC Turbo/Flash Charging (dc-fast)".into(),
        0x03 => "Priority Charging (port-priority)".into(),
        0x04 => "Custom Charging Mode (Wi-Fi only per app) (custom)".into(),
        other => format!("unknown-0x{other:02X}"),
    }
}

/// Clock style label from `AA 01 DATA[42]`.
pub const fn clock_style_label(style: u8) -> Option<&'static str> {
    match style {
        0 => Some("Centered (style 1)"),
        1 => Some("Left-aligned (style 2)"),
        _ => None,
    }
}

/// Time format label from `AA 01 DATA[41]`.
pub const fn time_format_label(fmt: u8) -> Option<&'static str> {
    match fmt {
        0 => Some("12-hour"),
        1 => Some("24-hour"),
        _ => None,
    }
}

/// Decoded 36-byte charging-mode block (`11 04 DATA` and `AA 01 DATA[4..40]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodedModeBlock {
    pub mode_code: u8,
    pub mode_name: String,
    pub mode_params_hex: String,
    pub selected_ports: Option<u8>,
    pub selected_ports_bitmask: Option<Vec<String>>,
}

pub fn decode_mode_block(block: &[u8]) -> Result<DecodedModeBlock, ProtocolError> {
    if block.is_empty() {
        return Err(ProtocolError::InvalidValue("empty mode block".into()));
    }
    let code = block[0];
    let (selected_ports, selected_ports_bitmask) = if code == 0x03 && block.len() > 1 {
        let mask = block[1];
        let ports = (0..8)
            .filter(|&b| (mask >> b) & 1 != 0)
            .map(|b| format!("C{}", b + 1))
            .collect();
        (Some(mask), Some(ports))
    } else {
        (None, None)
    };
    Ok(DecodedModeBlock {
        mode_code: code,
        mode_name: mode_name(code),
        mode_params_hex: hex::encode(&block[1..]),
        selected_ports,
        selected_ports_bitmask,
    })
}

/// Screensaver / appearance configuration carried in `AA 01 DATA[40..]` and `SET 05`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreensaverConfig {
    pub enabled: bool,
    pub time_24h: bool,
    pub clock_style: u8,
    pub wallpaper: String,
    pub stored: Vec<String>,
}

impl ScreensaverConfig {
    /// Encode the 9 `SET 05` / `AA 01 DATA[40..49]` bytes.
    pub fn block(&self) -> Result<[u8; 9], ProtocolError> {
        let mut out = [0u8; 9];
        out[0] = u8::from(self.enabled);
        out[1] = u8::from(self.time_24h);
        out[2] = self.clock_style;
        if self.wallpaper == NO_WALLPAPER {
            out[3..9].fill(0xFF);
        } else {
            let bytes = self.wallpaper.as_bytes();
            if bytes.len() != 6 || !bytes.iter().all(|&b| (0x21..=0x7E).contains(&b)) {
                return Err(ProtocolError::InvalidValue(format!(
                    "invalid wallpaper id {:?}",
                    self.wallpaper
                )));
            }
            out[3..9].copy_from_slice(bytes);
        }
        Ok(out)
    }
}

/// Decode 6 raw wallpaper bytes as the app reads them (`0xFF * 6` or `< 6` bytes -> `"FFFFFF"`).
pub fn wallpaper_id(raw: &[u8]) -> String {
    if raw.len() < 6 || raw[..6] == [0xFF; 6] {
        return NO_WALLPAPER.to_string();
    }
    raw[..6].iter().map(|&b| b as char).collect()
}

/// Whether `wid` is a valid 6-character printable non-space ASCII wallpaper ID.
pub fn valid_wallpaper_id(wid: &str) -> bool {
    wid.len() == 6 && wid.bytes().all(|b| (0x21..=0x7E).contains(&b))
}

/// Parse `ScreensaverConfig` from `AA 01` payload bytes (`None` if `< 49` bytes).
pub fn parse_screensaver(data: &[u8]) -> Option<ScreensaverConfig> {
    if data.len() < SCREENSAVER_END {
        return None;
    }
    let mut stored = Vec::new();
    if data.len() > WALLPAPER_LIST_OFFSET {
        let count = data[WALLPAPER_LIST_OFFSET] as usize;
        for k in 0..count {
            let start = WALLPAPER_LIST_OFFSET + 1 + 6 * k;
            if start + 6 > data.len() {
                break;
            }
            let wid = wallpaper_id(&data[start..start + 6]);
            if wid != NO_WALLPAPER && valid_wallpaper_id(&wid) && !stored.contains(&wid) {
                stored.push(wid);
            }
        }
    }
    Some(ScreensaverConfig {
        enabled: data[40] == 1,
        time_24h: data[41] == 1,
        clock_style: data[42],
        wallpaper: wallpaper_id(&data[43..49]),
        stored,
    })
}

/// Complete decoded `AA 01` charger state snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub timestamp: f64,
    pub mode_code: u8,
    pub mode_label: String,
    pub mode_detail: String,
    pub mcu_version: Option<u16>,
    pub raw_frame: String,
    pub mode_block: Vec<u8>,
    pub brightness: Option<u8>,
    pub sleep_time: Option<u8>,
    pub screensaver: Option<ScreensaverConfig>,
}

/// Parse an `AA 01` device-state response frame into a [`StateSnapshot`].
pub fn parse_state_frame(frame: &Frame, timestamp: f64) -> Result<StateSnapshot, ProtocolError> {
    if !frame.crc_ok {
        return Err(ProtocolError::InvalidFrame("CRC mismatch".into()));
    }
    if frame.sof != SOF_QUERY || frame.cmd != QUERY_STATE {
        return Err(ProtocolError::InvalidFrame(format!(
            "not a state reply ({:02X} {:02X})",
            frame.sof, frame.cmd
        )));
    }
    if frame.data.len() < 50 {
        return Err(ProtocolError::InvalidFrame(format!(
            "state payload not decodable ({} bytes)",
            frame.data.len()
        )));
    }
    let d = &frame.data;
    let mcu_version = u16::from_be_bytes([d[0], d[1]]);
    let brightness = d[2];
    let sleep_time = d[3];
    let mode_block = d[4..4 + MODE_BLOCK_LEN].to_vec();
    let decoded_mode = decode_mode_block(&mode_block)?;
    let code = decoded_mode.mode_code;
    let label = mode_label(code);
    let detail = if code == 3 {
        if let Some(ports) = &decoded_mode.selected_ports_bitmask {
            format!(
                "priority ports: {}",
                if ports.is_empty() {
                    "none".to_string()
                } else {
                    ports.join(", ")
                }
            )
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    Ok(StateSnapshot {
        timestamp,
        mode_code: code,
        mode_label: label,
        mode_detail: detail,
        mcu_version: Some(mcu_version),
        raw_frame: frame.raw_hex(),
        mode_block,
        brightness: Some(brightness),
        sleep_time: Some(sleep_time),
        screensaver: parse_screensaver(d),
    })
}

/// Compare `AA 01` state payload bytes before and after a write.
///
/// Returns `(wrong, others)` where `wrong` are expected byte offsets that did not match `expect`,
/// and `others` are byte offsets outside `expect` that changed unexpectedly.
pub fn diff_state_readback(
    before: &[u8],
    after: &[u8],
    expect: &BTreeMap<usize, u8>,
) -> (Vec<usize>, Vec<usize>) {
    let wrong: Vec<usize> = expect
        .iter()
        .filter_map(|(&idx, &val)| {
            if after.get(idx).copied() != Some(val) {
                Some(idx)
            } else {
                None
            }
        })
        .collect();

    let max_len = before.len().max(after.len());
    let others: Vec<usize> = (0..max_len)
        .filter(|&i| !expect.contains_key(&i) && before.get(i) != after.get(i))
        .collect();

    (wrong, others)
}

/// Format read-back mismatch text identically to `protocol.format_readback_mismatch`.
pub fn format_readback_mismatch(wrong: &[usize], others: &[usize], note: &str) -> String {
    let w = if wrong.is_empty() {
        String::new()
    } else {
        format!("{wrong:?}")
    };
    let o = if others.is_empty() {
        String::new()
    } else {
        format!("{others:?}")
    };
    let body = format!("read-back mismatch at {w} other bytes changed {o}");
    format!("{note}{}", body.trim())
}
