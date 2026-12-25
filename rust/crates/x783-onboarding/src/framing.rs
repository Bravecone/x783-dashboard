//! Strict X783 onboarding wire framing (`AA`/`11`/`EE` + big-endian length + little-endian CRC-16).

use std::fmt;

use x783_protocol::crc16_modbus;

use crate::error::OnboardingError;

pub const QUERY: u8 = 0xAA;
pub const SET: u8 = 0x11;
pub const NOTIFY: u8 = 0xEE;
pub const MAX_PAYLOAD: usize = 4096;

#[inline]
pub fn crc16(data: &[u8]) -> u16 {
    crc16_modbus(data)
}

#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub sof: u8,
    pub cmd: u8,
    pub data: Vec<u8>,
}

impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("sof", &format_args!("0x{:02X}", self.sof))
            .field("cmd", &format_args!("0x{:02X}", self.cmd))
            .field("len", &self.data.len())
            .finish()
    }
}

impl Frame {
    pub fn new(sof: u8, cmd: u8, data: impl Into<Vec<u8>>) -> Self {
        Self {
            sof,
            cmd,
            data: data.into(),
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, OnboardingError> {
        if !matches!(self.sof, QUERY | SET | NOTIFY) {
            return Err(OnboardingError::protocol("invalid_header"));
        }
        if self.data.is_empty() || self.data.len() > MAX_PAYLOAD {
            return Err(OnboardingError::protocol("invalid_payload_length"));
        }
        let mut out = Vec::with_capacity(self.data.len() + 6);
        out.push(self.sof);
        out.push(self.cmd);
        let len_u16 = self.data.len() as u16;
        out.extend_from_slice(&len_u16.to_be_bytes());
        out.extend_from_slice(&self.data);
        let crc = crc16(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    pub fn decode(raw: &[u8]) -> Result<Self, OnboardingError> {
        if raw.len() < 7 {
            return Err(OnboardingError::protocol("short_frame"));
        }
        let length = u16::from_be_bytes([raw[2], raw[3]]) as usize;
        if !(1..=MAX_PAYLOAD).contains(&length) || raw.len() != length + 6 {
            return Err(OnboardingError::protocol("invalid_frame_length"));
        }
        if !matches!(raw[0], QUERY | SET | NOTIFY) {
            return Err(OnboardingError::protocol("invalid_sof"));
        }
        let expected = u16::from_le_bytes([raw[raw.len() - 2], raw[raw.len() - 1]]);
        if crc16(&raw[..raw.len() - 2]) != expected {
            return Err(OnboardingError::protocol("invalid_crc"));
        }
        Ok(Self {
            sof: raw[0],
            cmd: raw[1],
            data: raw[4..raw.len() - 2].to_vec(),
        })
    }
}

/// Fail-closed frame reassembly stream. No resynchronization after malformed input; poisoned until `reset()`.
#[derive(Debug, Default)]
pub struct FrameStream {
    buffer: Vec<u8>,
    poisoned: bool,
}

impl FrameStream {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.buffer.clear();
        self.poisoned = false;
    }

    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<Frame>, OnboardingError> {
        if self.poisoned {
            return Err(OnboardingError::protocol("stream_poisoned"));
        }
        let res = (|| {
            if chunk.is_empty() || chunk.len() > 65_536 {
                return Err(OnboardingError::protocol("invalid_fragment"));
            }
            self.buffer.extend_from_slice(chunk);
            let mut frames = Vec::new();
            while !self.buffer.is_empty() {
                if !matches!(self.buffer[0], QUERY | SET | NOTIFY) {
                    return Err(OnboardingError::protocol("invalid_sof"));
                }
                if self.buffer.len() < 4 {
                    break;
                }
                let length = u16::from_be_bytes([self.buffer[2], self.buffer[3]]) as usize;
                if !(1..=MAX_PAYLOAD).contains(&length) {
                    return Err(OnboardingError::protocol("invalid_payload_length"));
                }
                let size = length + 6;
                if self.buffer.len() < size {
                    break;
                }
                frames.push(Frame::decode(&self.buffer[..size])?);
                self.buffer.drain(..size);
            }
            Ok(frames)
        })();
        if res.is_err() {
            self.buffer.clear();
            self.poisoned = true;
        }
        res
    }

    pub fn finish(&mut self) -> Result<(), OnboardingError> {
        if self.poisoned || !self.buffer.is_empty() {
            self.poisoned = true;
            self.buffer.clear();
            return Err(OnboardingError::protocol("incomplete_stream"));
        }
        Ok(())
    }
}

pub fn fragment(raw: &[u8], payload_limit: usize) -> Result<Vec<Vec<u8>>, OnboardingError> {
    if raw.is_empty() || !(1..=512).contains(&payload_limit) {
        return Err(OnboardingError::protocol("invalid_fragment_limit"));
    }
    Ok(raw.chunks(payload_limit).map(|c| c.to_vec()).collect())
}
