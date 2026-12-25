//! ZC `0xD0` GATT multi-packet envelope (`packetize` / `PacketAssembler`).
//!
//! Distinct from inner `AA`/`11`/`EE` framing and its own CRC. Requires ordered, non-duplicate packets.

use crate::error::OnboardingError;
use crate::framing::{MAX_PAYLOAD, crc16};

pub fn packetize(raw: &[u8], limit: usize) -> Result<Vec<Vec<u8>>, OnboardingError> {
    if raw.is_empty() || !(1..=512).contains(&limit) {
        return Err(OnboardingError::protocol("invalid_packet_limit"));
    }
    if raw.len() <= limit {
        return Ok(vec![raw.to_vec()]);
    }
    if limit <= 7 {
        return Err(OnboardingError::protocol("packet_limit_too_small"));
    }
    let first_size = limit - 7;
    let later_size = limit - 5;
    let count = 1 + (raw.len() - first_size).div_ceil(later_size);
    if count > 65_535 {
        return Err(OnboardingError::protocol("too_many_packets"));
    }
    let mut result = Vec::with_capacity(count);
    let mut offset = 0usize;
    for index in 0..count {
        let is_final = index == count - 1;
        let size = if index == 0 { first_size } else { later_size };
        let end = (offset + size).min(raw.len());
        let mut body = Vec::with_capacity((end - offset) + 7);
        body.push(0xD0);
        let idx_val: u16 = if is_final { 65_535 } else { index as u16 };
        body.extend_from_slice(&idx_val.to_be_bytes());
        if index == 0 {
            body.extend_from_slice(&(count as u16).to_be_bytes());
        }
        body.extend_from_slice(&raw[offset..end]);
        let crc = crc16(&body);
        body.extend_from_slice(&crc.to_le_bytes());
        result.push(body);
        offset = end;
    }
    Ok(result)
}

#[derive(Debug, Default)]
pub struct PacketAssembler {
    count: Option<usize>,
    next: usize,
    buffer: Vec<u8>,
    poisoned: bool,
}

impl PacketAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.count = None;
        self.next = 0;
        self.buffer.clear();
        self.poisoned = false;
    }

    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    pub fn feed(&mut self, packet: &[u8]) -> Result<Option<Vec<u8>>, OnboardingError> {
        if self.poisoned {
            return Err(OnboardingError::protocol("packet_stream_poisoned"));
        }
        let res = (|| {
            if packet.is_empty() || packet.len() > 65_536 {
                return Err(OnboardingError::protocol("invalid_packet"));
            }
            if packet[0] != 0xD0 {
                if self.count.is_some() {
                    return Err(OnboardingError::protocol("mixed_packet_stream"));
                }
                return Ok(Some(packet.to_vec()));
            }
            if packet.len() < 6 {
                return Err(OnboardingError::protocol("short_d0_packet"));
            }
            let expected_crc =
                u16::from_le_bytes([packet[packet.len() - 2], packet[packet.len() - 1]]);
            if crc16(&packet[..packet.len() - 2]) != expected_crc {
                return Err(OnboardingError::protocol("invalid_packet_crc"));
            }
            let index = u16::from_be_bytes([packet[1], packet[2]]) as usize;
            let mut offset = 3usize;
            if index == 0 {
                if self.count.is_some() || packet.len() < 8 {
                    return Err(OnboardingError::protocol("unexpected_d0_first"));
                }
                let count = u16::from_be_bytes([packet[3], packet[4]]) as usize;
                if !(2..=(MAX_PAYLOAD + 6)).contains(&count) {
                    return Err(OnboardingError::protocol("invalid_d0_count"));
                }
                self.count = Some(count);
                offset = 5;
            }
            let count = self
                .count
                .ok_or_else(|| OnboardingError::protocol("d0_first_required"))?;
            let expected = if self.next == count - 1 {
                65_535
            } else {
                self.next
            };
            if index != expected {
                return Err(OnboardingError::protocol("d0_sequence_mismatch"));
            }
            let payload = &packet[offset..packet.len() - 2];
            if payload.is_empty() || self.buffer.len() + payload.len() > MAX_PAYLOAD + 6 {
                return Err(OnboardingError::protocol("invalid_d0_payload_size"));
            }
            self.buffer.extend_from_slice(payload);
            self.next += 1;
            if index == 65_535 {
                let result = self.buffer.clone();
                self.reset();
                return Ok(Some(result));
            }
            Ok(None)
        })();
        if res.is_err() {
            self.buffer.clear();
            self.poisoned = true;
        }
        res
    }

    pub fn finish(&mut self) -> Result<(), OnboardingError> {
        if self.poisoned || self.count.is_some() {
            self.buffer.clear();
            self.poisoned = true;
            return Err(OnboardingError::protocol("incomplete_packet_stream"));
        }
        Ok(())
    }
}
