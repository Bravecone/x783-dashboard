//! CRC-16/MODBUS implementation matching the X783 wire protocol.
//!
//! Polynomial `0x8005` reflected (`0xA001`), initial value `0xFFFF`, xorout `0x0000`,
//! appended little-endian to `SOF || CMD || LEN_BE || DATA`.

const fn make_modbus_table() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut b = 0usize;
    while b < 256 {
        let mut c = b as u16;
        let mut bit = 0;
        while bit < 8 {
            if c & 1 != 0 {
                c = (c >> 1) ^ 0xA001;
            } else {
                c >>= 1;
            }
            bit += 1;
        }
        table[b] = c;
        b += 1;
    }
    table
}

const MODBUS_TABLE: [u16; 256] = make_modbus_table();

/// Compute CRC-16/MODBUS over `data`.
#[inline]
pub fn crc16_modbus(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in data {
        let idx = ((crc ^ (b as u16)) & 0xFF) as usize;
        crc = (crc >> 8) ^ MODBUS_TABLE[idx];
    }
    crc
}
