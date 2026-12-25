//! Allow-listed X783 query and SET command builders, time payload codec, and acknowledgement parsers.
//!
//! Safety invariants preserved from `desktop/x783_dashboard/protocol.py`:
//! - Only `AA 01` (state) and `AA 06` (port power) are authorized read-only queries.
//! - Only byte-identical observed charging-mode frames (`0x00`, `0x01`, `0x03/0x01`, `0x03/0x05`)
//!   are buildable; DC Turbo (`0x02`), Custom (`0x04`), and uncaptured Priority masks are refused.
//! - Only live-validated brightness levels (`20, 40, 60, 80, 100`) are allowed.
//! - Only official screen-timer values (`0, 1, 5, 10, 30`) are allowed.
//! - `CLOCK_SYNC_CONFIRMED` remains `false` (blocking the retired daily sync); `TIME_INIT_VALIDATED`
//!   remains `true` (allowing one-shot connection/manual `SET 06`).
//! - `NETWORK_RESET_COMMAND` is `None`. `build_factory_reset_frame` emits only the exact official
//!   packet `1103000100D9D7`, and execution remains hard-denied in production builds.

use jiff::civil::{Date, DateTime};
use jiff::tz::Offset;
use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;
use crate::frame::{Frame, SOF_NOTIFY, SOF_QUERY, SOF_SET, build_frame, build_raw_query};
use crate::ports::QUERY_PORTS;
use crate::state::{MODE_BLOCK_LEN, QUERY_STATE, clock_style_label, time_format_label};

// ----------------------------------------------------------------------------- Read-only queries
pub const ALLOWED_QUERIES: [u8; 2] = [QUERY_STATE, QUERY_PORTS];

/// Build one of the two authorized read-only queries (`AA 01` or `AA 06`). Anything else is refused.
pub fn build_allowed_query(cmd: u8) -> Result<Vec<u8>, ProtocolError> {
    if !ALLOWED_QUERIES.contains(&cmd) {
        return Err(ProtocolError::NotAuthorized(format!(
            "query 0x{cmd:02X} is not authorised for this application"
        )));
    }
    let frame = build_raw_query(cmd);
    if frame.first().copied() != Some(SOF_QUERY) {
        return Err(ProtocolError::NotAuthorized(
            "refusing to send a non-query frame".into(),
        ));
    }
    Ok(frame)
}

// ----------------------------------------------------------------------------- Charging-mode writes
pub const SET_CHARGING_MODE: u8 = 0x04;
pub const PRIORITY_PORTS: [&str; 3] = ["C1", "C2", "C3"];
pub const PRIORITY_MAX_SELECTION: usize = 3;
pub const ALL_PRIORITY_MASKS: [u8; 7] = [1, 2, 3, 4, 5, 6, 7];
pub const OBSERVED_MODE_ACK: &str = "1104000100D8A3";
pub const PRIORITY_AWAITING_CAPTURE: &str =
    "supported by the official app, but not yet captured - not enabled";

/// Exact byte-identical captured mode frames (mode 0x00 and 0x01).
pub fn observed_set_mode_frame(code: u8) -> Option<String> {
    match code {
        0x00 => Some(format!("1104002400{}915A", "00".repeat(35))),
        0x01 => Some(format!("1104002401{}5087", "00".repeat(35))),
        _ => None,
    }
}

/// Exact byte-identical captured Priority mode frames (masks 0x01 = C1 and 0x05 = C1+C3).
pub fn observed_priority_frame(mask: u8) -> Option<String> {
    match mask {
        0x01 => Some(format!("110400240301{}FDBC", "00".repeat(34))),
        0x05 => Some(format!("110400240305{}487C", "00".repeat(34))),
        _ => None,
    }
}

/// App encoding of a Priority selection (e.g. `["C1", "C3"] -> 0x05`).
pub fn priority_mask(ports: &[&str]) -> Result<u8, ProtocolError> {
    if ports.is_empty() {
        return Err(ProtocolError::InvalidValue(
            "select at least one priority port".into(),
        ));
    }
    let mut mask = 0u8;
    let mut seen = [false; 3];
    for &p in ports {
        let Some(idx) = PRIORITY_PORTS.iter().position(|&cand| cand == p) else {
            return Err(ProtocolError::InvalidValue(format!(
                "not a Priority port: {p} (allowed: {})",
                PRIORITY_PORTS.join(", ")
            )));
        };
        if seen[idx] {
            return Err(ProtocolError::InvalidValue("duplicate priority port".into()));
        }
        seen[idx] = true;
        mask |= 1u8 << idx;
    }
    if ports.len() > PRIORITY_MAX_SELECTION {
        return Err(ProtocolError::InvalidValue(format!(
            "at most {PRIORITY_MAX_SELECTION} priority ports"
        )));
    }
    Ok(mask)
}

/// Inverse of [`priority_mask`] for valid app masks (`0x01..=0x07`), in app order.
pub fn priority_ports(mask: u8) -> Result<Vec<&'static str>, ProtocolError> {
    if mask == 0 || mask >= (1u8 << PRIORITY_PORTS.len()) {
        return Err(ProtocolError::InvalidValue(format!(
            "invalid priority mask {mask}"
        )));
    }
    Ok(PRIORITY_PORTS
        .iter()
        .enumerate()
        .filter_map(|(i, &p)| if (mask >> i) & 1 != 0 { Some(p) } else { None })
        .collect())
}

/// Human label for a valid priority mask (e.g. `0x05 -> "USB-C1 + USB-C3"`).
pub fn priority_label(mask: u8) -> Result<String, ProtocolError> {
    let ports = priority_ports(mask)?;
    Ok(ports
        .into_iter()
        .map(|p| format!("USB-{p}"))
        .collect::<Vec<_>>()
        .join(" + "))
}

/// Whether `mask` has a reviewed, captured Priority frame enabled for sending.
#[inline]
pub fn priority_enabled(mask: u8) -> bool {
    observed_priority_frame(mask).is_some()
}

/// Build the 36-byte mode block for an authorized charging mode.
pub fn build_mode_block(code: u8, prio_mask: Option<u8>) -> Result<[u8; MODE_BLOCK_LEN], ProtocolError> {
    match code {
        0x00 | 0x01 => {
            if prio_mask.is_some() {
                return Err(ProtocolError::NotAuthorized(
                    "priority ports are only valid for Priority mode".into(),
                ));
            }
            let mut block = [0u8; MODE_BLOCK_LEN];
            block[0] = code;
            Ok(block)
        }
        0x03 => {
            let Some(mask) = prio_mask else {
                return Err(ProtocolError::NotAuthorized(
                    "select 1-3 Priority ports (C1, C2, C3)".into(),
                ));
            };
            if !ALL_PRIORITY_MASKS.contains(&mask) {
                return Err(ProtocolError::NotAuthorized(
                    "select 1-3 Priority ports (C1, C2, C3)".into(),
                ));
            }
            if !priority_enabled(mask) {
                let lbl = priority_label(mask).unwrap_or_else(|_| format!("0x{mask:02X}"));
                return Err(ProtocolError::NotAuthorized(format!(
                    "Priority {lbl}: {PRIORITY_AWAITING_CAPTURE}"
                )));
            }
            let mut block = [0u8; MODE_BLOCK_LEN];
            block[0] = code;
            block[1] = mask;
            Ok(block)
        }
        other => Err(ProtocolError::NotAuthorized(format!(
            "charging mode 0x{other:02X} is not enabled for writing"
        ))),
    }
}

/// Build ONLY byte-identical captured `11 04` charging-mode frames (including exact CRC verification).
pub fn build_set_mode_frame(code: u8, prio_mask: Option<u8>) -> Result<Vec<u8>, ProtocolError> {
    let block = build_mode_block(code, prio_mask)?;
    let frame = build_frame(SOF_SET, SET_CHARGING_MODE, &block)?;
    let expected = if code == 0x03 {
        prio_mask.and_then(observed_priority_frame)
    } else {
        observed_set_mode_frame(code)
    };
    if Some(hex::encode_upper(&frame)) != expected {
        return Err(ProtocolError::NotAuthorized(
            "refusing to send a set-mode frame that differs from the observed one".into(),
        ));
    }
    Ok(frame)
}

/// Status byte of a `11 04` acknowledgement (`0x00` = accepted).
pub fn ack_status(frame: &Frame) -> Result<u8, ProtocolError> {
    set_ack_status(frame, SET_CHARGING_MODE)
}

// ----------------------------------------------------------------------------- LCD brightness (SET 01)
pub const SET_BRIGHTNESS: u8 = 0x01;
pub const NOTIFY_BRIGHTNESS_CHANGE: u8 = 0x01;
pub const BRIGHTNESS_APP_LEVELS: [u8; 5] = [20, 40, 60, 80, 100];
pub const BRIGHTNESS_VALIDATED_LEVELS: [u8; 5] = [20, 40, 60, 80, 100];
pub const BRIGHTNESS_NOT_VALIDATED: &str =
    "brightness control is not yet validated on this charger (owner-approved live test pending) - nothing is sent";

#[inline]
pub const fn brightness_control_available() -> bool {
    !BRIGHTNESS_VALIDATED_LEVELS.is_empty()
}

/// Build `11 01 0001 <level> CRC`. Refuses anything outside validated levels.
pub fn build_brightness_frame(level: u8, validation_test: bool) -> Result<Vec<u8>, ProtocolError> {
    let allowed: &[u8] = if validation_test {
        &BRIGHTNESS_APP_LEVELS
    } else {
        &BRIGHTNESS_VALIDATED_LEVELS
    };
    if !allowed.contains(&level) {
        let list = allowed
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(ProtocolError::NotAuthorized(format!(
            "brightness {level} % is not allowed (allowed: {list})"
        )));
    }
    let frame = build_frame(SOF_SET, SET_BRIGHTNESS, &[level])?;
    if frame.len() != 7 || frame[..5] != [SOF_SET, SET_BRIGHTNESS, 0x00, 0x01, level] {
        return Err(ProtocolError::NotAuthorized(
            "refusing to send an unexpected brightness frame".into(),
        ));
    }
    Ok(frame)
}

/// Status byte of a `11 01` brightness acknowledgement (`0x00` = accepted).
pub fn brightness_ack_status(frame: &Frame) -> Result<u8, ProtocolError> {
    set_ack_status(frame, SET_BRIGHTNESS)
}

/// Parse `EE 01` brightness-change notification (`Some(percent)` or `None`).
pub fn parse_brightness_notify(frame: &Frame) -> Option<u8> {
    if frame.crc_ok
        && frame.sof == SOF_NOTIFY
        && frame.cmd == NOTIFY_BRIGHTNESS_CHANGE
        && !frame.data.is_empty()
    {
        Some(frame.data[0])
    } else {
        None
    }
}

pub const NOTIFY_PIC_STATUS: u8 = 0x07;

/// Parse `EE 07` wallpaper download result (`Some(true)` downloaded, `Some(false)` failed).
pub fn parse_pic_status(frame: &Frame) -> Option<bool> {
    if frame.crc_ok
        && frame.sof == SOF_NOTIFY
        && frame.cmd == NOTIFY_PIC_STATUS
        && !frame.data.is_empty()
    {
        Some(frame.data[0] == 0)
    } else {
        None
    }
}

// ----------------------------------------------------------------------------- Display: timer, screensaver, time
pub const SET_SLEEP_TIME: u8 = 0x02;
pub const SET_SCREENSAVER: u8 = 0x05;
pub const SET_TIME: u8 = 0x06;

pub const SLEEP_TIME_APP_VALUES: [u8; 5] = [0, 1, 5, 10, 30];
pub const DISPLAY_SETTINGS_VALIDATED: bool = true;
pub const APPEARANCE_WRITES_VALIDATED: bool = true;
pub const CLOCK_SYNC_CONFIRMED: bool = false;
pub const TIME_INIT_VALIDATED: bool = true;

fn display_gate(validation_test: bool, cmd: u8) -> Result<(), ProtocolError> {
    if validation_test {
        return Ok(());
    }
    if cmd == SET_TIME && !CLOCK_SYNC_CONFIRMED {
        return Err(ProtocolError::NotAuthorized(
            "clock sync is not confirmed on this charger's display yet".into(),
        ));
    }
    if !DISPLAY_SETTINGS_VALIDATED {
        return Err(ProtocolError::NotAuthorized(
            "display timer / screensaver commands are not validated on this charger yet".into(),
        ));
    }
    Ok(())
}

/// Build `11 02 0001 <minutes> CRC` for official screen-timer values (`0, 1, 5, 10, 30`).
pub fn build_sleep_time_frame(minutes: u8, validation_test: bool) -> Result<Vec<u8>, ProtocolError> {
    display_gate(validation_test, SET_SLEEP_TIME)?;
    if !SLEEP_TIME_APP_VALUES.contains(&minutes) {
        return Err(ProtocolError::NotAuthorized(format!(
            "screen timer {minutes} is not one of the app's values {SLEEP_TIME_APP_VALUES:?}"
        )));
    }
    build_frame(SOF_SET, SET_SLEEP_TIME, &[minutes])
}

/// Gate for `SET 05` appearance byte edits (`before[1..]` vs `after[1..]`).
pub fn check_screensaver_change(
    before: &[u8],
    after: &[u8],
    validation_test: bool,
) -> Result<(), ProtocolError> {
    if before.len() != 9 || after.len() != 9 {
        return Err(ProtocolError::NotAuthorized(
            "screensaver block must be 9 bytes".into(),
        ));
    }
    if before[1..] == after[1..] {
        return Ok(());
    }
    if !(APPEARANCE_WRITES_VALIDATED || validation_test) {
        return Err(ProtocolError::NotAuthorized(
            "changing the clock style, time format or wallpaper is not validated on this charger yet".into(),
        ));
    }
    if clock_style_label(after[2]).is_none() || time_format_label(after[1]).is_none() {
        return Err(ProtocolError::NotAuthorized(
            "clock style / time format outside the app's values".into(),
        ));
    }
    Ok(())
}

/// Build `11 05 0009 <block> CRC` for a validated 9-byte screensaver block.
pub fn build_screensaver_frame(block: &[u8], validation_test: bool) -> Result<Vec<u8>, ProtocolError> {
    display_gate(validation_test, SET_SCREENSAVER)?;
    if block.len() != 9 || block[0] > 1 || block[1] > 1 || block[2] > 1 {
        return Err(ProtocolError::NotAuthorized(format!(
            "screensaver block {} outside the app's values",
            hex::encode(block)
        )));
    }
    let wid = &block[3..9];
    if wid != [0xFF; 6] && !wid.iter().all(|&b| (0x21..=0x7E).contains(&b)) {
        return Err(ProtocolError::NotAuthorized(format!(
            "wallpaper id {:?} is not 6 printable ASCII characters",
            wid
        )));
    }
    build_frame(SOF_SET, SET_SCREENSAVER, block)
}

// ----------------------------------------------------------------------------- SET 06 time payload
/// Encode a naive local datetime and UTC offset (minutes east of UTC) into the 9-byte `SET 06` payload.
pub fn time_payload(local: DateTime, utc_offset_minutes: i32) -> [u8; 9] {
    let sign = if utc_offset_minutes >= 0 { 1u8 } else { 0u8 };
    let off = utc_offset_minutes.unsigned_abs();
    [
        local.second() as u8,
        local.minute() as u8,
        local.hour() as u8,
        local.weekday().to_monday_one_offset() as u8,
        local.day() as u8,
        local.month() as u8,
        sign,
        (off / 60) as u8,
        (off % 60) as u8,
    ]
}

/// A decoded 9-byte `SET 06` payload (carries no year).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimePayload {
    pub second: u8,
    pub minute: u8,
    pub hour: u8,
    /// ISO weekday `1..=7` (`1` = Monday, `7` = Sunday).
    pub weekday: u8,
    pub day: u8,
    pub month: u8,
    /// Minutes east of UTC (positive = east, negative = west).
    pub utc_offset_minutes: i32,
}

impl TimePayload {
    /// Construct the naive local datetime at `year`.
    pub fn local(self, year: i16) -> Result<DateTime, ProtocolError> {
        let date = Date::new(year, self.month as i8, self.day as i8)
            .map_err(|e| ProtocolError::InvalidValue(format!("invalid date: {e}")))?;
        Ok(date.at(self.hour as i8, self.minute as i8, self.second as i8, 0))
    }

    /// Instant (UTC Unix epoch seconds) denoted by this payload at `year`.
    pub fn utc_epoch(self, year: i16) -> Result<f64, ProtocolError> {
        let local = self.local(year)?;
        let offset = Offset::from_seconds(self.utc_offset_minutes * 60)
            .map_err(|e| ProtocolError::InvalidValue(format!("invalid UTC offset: {e}")))?;
        let ts = offset
            .to_timestamp(local)
            .map_err(|e| ProtocolError::InvalidValue(format!("timestamp error: {e}")))?;
        Ok(ts.as_second() as f64)
    }
}

/// Strict decoder for a 9-byte `SET 06` time payload.
pub fn decode_time_payload(data: &[u8]) -> Result<TimePayload, ProtocolError> {
    if data.len() != 9 {
        return Err(ProtocolError::InvalidValue(format!(
            "time payload must be 9 bytes, got {}",
            data.len()
        )));
    }
    let [sec, minute, hour, weekday, day, month, sign, tzh, tzm] =
        [data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7], data[8]];
    if sec > 59
        || minute > 59
        || hour > 23
        || !(1..=7).contains(&weekday)
        || !(1..=31).contains(&day)
        || !(1..=12).contains(&month)
    {
        return Err(ProtocolError::InvalidValue(format!(
            "time payload fields out of range: {}",
            hex::encode(data)
        )));
    }
    if sign > 1 || tzh > 14 || tzm > 59 {
        return Err(ProtocolError::InvalidValue(format!(
            "time zone fields out of range: {}",
            hex::encode(data)
        )));
    }
    let off = i32::from(tzh) * 60 + i32::from(tzm);
    let signed = if sign == 1 { off } else { -off };
    Ok(TimePayload {
        second: sec,
        minute,
        hour,
        weekday,
        day,
        month,
        utc_offset_minutes: signed,
    })
}

/// Seconds by which `payload` at `year` is ahead (`+`) or behind (`-`) `true_utc_epoch`.
pub fn time_payload_offset_s(
    payload: &[u8],
    year: i16,
    true_utc_epoch: f64,
) -> Result<f64, ProtocolError> {
    Ok(decode_time_payload(payload)?.utc_epoch(year)? - true_utc_epoch)
}

/// Build `SET 06` for the retired daily clock sync (locked while `CLOCK_SYNC_CONFIRMED == false`).
pub fn build_time_frame(
    local: DateTime,
    utc_offset_minutes: i32,
    validation_test: bool,
) -> Result<Vec<u8>, ProtocolError> {
    display_gate(validation_test, SET_TIME)?;
    if !(-14 * 60..=14 * 60).contains(&utc_offset_minutes) {
        return Err(ProtocolError::NotAuthorized("implausible UTC offset".into()));
    }
    build_frame(SOF_SET, SET_TIME, &time_payload(local, utc_offset_minutes))
}

/// Build `SET 06` for connection-time / manual clock initialization (`TIME_INIT_VALIDATED == true`).
pub fn build_time_init_frame(
    local: DateTime,
    utc_offset_minutes: i32,
) -> Result<Vec<u8>, ProtocolError> {
    if !TIME_INIT_VALIDATED {
        return Err(ProtocolError::NotAuthorized(
            "clock initialisation is not validated".into(),
        ));
    }
    if !(-14 * 60..=14 * 60).contains(&utc_offset_minutes) {
        return Err(ProtocolError::NotAuthorized("implausible UTC offset".into()));
    }
    build_frame(SOF_SET, SET_TIME, &time_payload(local, utc_offset_minutes))
}

/// Status byte of an `11 <cmd> 0001 <status>` acknowledgement (`0x00` = success).
pub fn set_ack_status(frame: &Frame, cmd: u8) -> Result<u8, ProtocolError> {
    if !frame.crc_ok || frame.sof != SOF_SET || frame.cmd != cmd || frame.data.len() != 1 {
        return Err(ProtocolError::InvalidFrame(format!(
            "unexpected acknowledgement {}",
            frame.raw_hex()
        )));
    }
    Ok(frame.data[0])
}

// ----------------------------------------------------------------------------- Device management (factory reset)
pub const SET_FACTORY_RESET: u8 = 0x03;
pub const FACTORY_RESET_FRAME: &str = "1103000100D9D7";
pub const FACTORY_RESET_ACK_TIMEOUT_S: f64 = 10.0;
/// Network-only reset has no verified command in the official enum.
pub const NETWORK_RESET_COMMAND: Option<u8> = None;

/// Build `11 03 0001 00 CRC`, byte-identical to the official encoder's packet.
///
/// NOTE: Remote reset remains hardware-unvalidated and disabled in all production builds.
/// Callers must enforce the execution gate in `x783-core` before ever transmitting.
pub fn build_factory_reset_frame() -> Result<Vec<u8>, ProtocolError> {
    let frame = build_frame(SOF_SET, SET_FACTORY_RESET, &[0x00])?;
    if hex::encode_upper(&frame) != FACTORY_RESET_FRAME {
        return Err(ProtocolError::NotAuthorized(
            "refusing to send a factory-reset frame that differs from the official packet".into(),
        ));
    }
    Ok(frame)
}
