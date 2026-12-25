//! Low-level X783 binary frame codec and BLE notification reassembler.
//!
//! Wire format:
//! ```text
//! +------+------+-----------+-----------+-----------------+
//! | SOF  | CMD  | LEN (BE)  | DATA[LEN] | CRC16 (LE)      |
//! | 1 B  | 1 B  | 2 B       | LEN B     | 2 B             |
//! +------+------+-----------+-----------+-----------------+
//! ```

use crate::crc::crc16_modbus;
use crate::error::ProtocolError;

pub const SOF_SET: u8 = 0x11;
pub const SOF_QUERY: u8 = 0xAA;
pub const SOF_NOTIFY: u8 = 0xEE;

pub const BLE_SERVICE_UUID: &str = "0000ffe0-0000-1000-8000-00805f9b34fb";
pub const BLE_CHAR_UUID: &str = "0000ffe1-0000-1000-8000-00805f9b34fb";
pub const BLE_ADV_NAME: &str = "ugreen-X783";

/// Maximum payload length accepted by `Reassembler` during stream resynchronization.
pub const MAX_REASSEMBLE_LEN: usize = 4096;

/// Whether `byte` is a recognized start-of-frame marker.
#[inline]
pub const fn is_known_sof(byte: u8) -> bool {
    matches!(byte, SOF_SET | SOF_QUERY | SOF_NOTIFY)
}

/// Human-readable frame kind name.
pub fn sof_name(sof: u8) -> String {
    match sof {
        SOF_SET => "set".to_string(),
        SOF_QUERY => "query".to_string(),
        SOF_NOTIFY => "notify".to_string(),
        other => format!("sof-0x{other:02X}"),
    }
}

/// Human-readable command name for `(sof, cmd)`.
pub fn command_name(sof: u8, cmd: u8) -> String {
    let known = match (sof, cmd) {
        (SOF_QUERY, 0x01) => Some("get device state"),
        (SOF_QUERY, 0x02) => Some("query 0x02"),
        (SOF_QUERY, 0x04) => Some("query 0x04"),
        (SOF_QUERY, 0x05) => Some("query 0x05"),
        (SOF_QUERY, 0x06) => Some("get real-time port power (V/I/P)"),
        (SOF_QUERY, 0x07) => Some("get OTA upgrade status/progress"),
        (SOF_QUERY, 0x08) => Some("get Wi-Fi SSID"),
        (SOF_QUERY, 0x09) => Some("get device name"),
        (SOF_QUERY, 0x0A) => Some("get product version"),
        (SOF_SET, 0x04) => Some("set charging mode"),
        (SOF_SET, 0x06) => Some("sync time"),
        _ => None,
    };
    match known {
        Some(name) => name.to_string(),
        None => format!("{} 0x{cmd:02X}", sof_name(sof)),
    }
}

/// A parsed X783 wire frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub sof: u8,
    pub cmd: u8,
    pub data: Vec<u8>,
    pub crc: u16,
    pub crc_ok: bool,
    pub raw: Vec<u8>,
    pub extra: Vec<u8>,
}

impl Frame {
    pub fn kind(&self) -> String {
        sof_name(self.sof)
    }

    pub fn name(&self) -> String {
        command_name(self.sof, self.cmd)
    }

    pub fn summary(&self) -> String {
        format!(
            "{:02X} {:02X} len={} crc={} {}",
            self.sof,
            self.cmd,
            self.data.len(),
            if self.crc_ok { "ok" } else { "BAD" },
            self.name()
        )
    }

    /// Lower-case hex encoding of `raw`.
    pub fn raw_hex(&self) -> String {
        hex::encode(&self.raw)
    }
}

/// Build an X783 wire frame with big-endian length and little-endian CRC-16/MODBUS.
pub fn build_frame(sof: u8, cmd: u8, data: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    if data.len() > u16::MAX as usize {
        return Err(ProtocolError::InvalidValue(format!(
            "frame payload too large ({} bytes)",
            data.len()
        )));
    }
    let len = data.len() as u16;
    let mut out = Vec::with_capacity(6 + data.len());
    out.push(sof);
    out.push(cmd);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(data);
    let crc = crc16_modbus(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(out)
}

/// Build a low-level query frame (`DATA = [0x00]`).
///
/// Note: Application callers MUST use [`crate::commands::build_allowed_query`] so only
/// authorized read-only queries (`AA 01` and `AA 06`) can be emitted.
pub fn build_raw_query(cmd: u8) -> Vec<u8> {
    build_frame(SOF_QUERY, cmd, &[0x00]).expect("1-byte payload always fits in u16")
}

/// Parse a single X783 frame from `raw`.
pub fn parse_frame(raw: &[u8]) -> Result<Frame, ProtocolError> {
    if raw.len() < 6 {
        return Err(ProtocolError::InvalidFrame(format!(
            "frame too short ({} bytes)",
            raw.len()
        )));
    }
    let ln = u16::from_be_bytes([raw[2], raw[3]]) as usize;
    let end = 4 + ln;
    if raw.len() < end + 2 {
        return Err(ProtocolError::InvalidFrame(format!(
            "truncated frame: LEN={ln} but only {} bytes",
            raw.len()
        )));
    }
    let crc = u16::from_le_bytes([raw[end], raw[end + 1]]);
    let crc_ok = crc16_modbus(&raw[..end]) == crc;
    Ok(Frame {
        sof: raw[0],
        cmd: raw[1],
        data: raw[4..end].to_vec(),
        crc,
        crc_ok,
        raw: raw[..end + 2].to_vec(),
        extra: raw[end + 2..].to_vec(),
    })
}

/// Accumulates BLE notification chunks into complete frames (frames may span multiple ATT PDUs).
///
/// Resynchronizes byte-by-byte on unknown SOF bytes or payloads exceeding [`MAX_REASSEMBLE_LEN`].
#[derive(Debug, Default, Clone)]
pub struct Reassembler {
    buf: Vec<u8>,
    bytes_discarded: usize,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of junk/resync bytes discarded so far.
    pub fn bytes_discarded(&self) -> usize {
        self.bytes_discarded
    }

    /// Buffered bytes currently waiting for more chunks.
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Clear buffered partial data.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Feed one notification chunk and return any complete frames extracted.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Frame> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while self.buf.len() >= 6 {
            if !is_known_sof(self.buf[0]) {
                self.buf.remove(0);
                self.bytes_discarded += 1;
                continue;
            }
            let ln = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
            if ln > MAX_REASSEMBLE_LEN {
                self.buf.remove(0);
                self.bytes_discarded += 1;
                continue;
            }
            let need = 6 + ln;
            if self.buf.len() < need {
                break;
            }
            if let Ok(frame) = parse_frame(&self.buf[..need]) {
                out.push(frame);
            }
            self.buf.drain(..need);
        }
        out
    }
}
