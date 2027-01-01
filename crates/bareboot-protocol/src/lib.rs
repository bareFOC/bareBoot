#![no_std]

/// UART Multibus addressed-envelope protocol (uart-multibus-transport):
/// envelope consts, the shared byte-fed parser, and channel-0 codecs.
///
/// The canonical implementation now lives in `bare-commons::multibus_wire`
/// (extract-bare-commons); this module re-exports it so existing
/// `bareboot_protocol::multibus::*` paths keep resolving to the same types,
/// and adds back the Katapult-specific [`node_uid_from_uid`] derivation,
/// which needs this crate's FastHash64.
pub mod multibus {
    pub use bare_commons::multibus_wire::*;

    /// Derive the 64-bit discovery `node_uid` from a node's factory UID bytes.
    /// Uses the same FastHash64 Katapult seed as the CAN UUID derivation so a
    /// node's identity is stable across transports.
    ///
    /// Source: formerly `bareboot-protocol/src/multibus.rs`
    /// (`node_uid_from_uid`), using `fasthash64` below.
    pub fn node_uid_from_uid(uid: &[u8]) -> u64 {
        crate::fasthash64(uid, crate::KATAPULT_UUID_SEED)
    }
}

/// Zero-dependency foundation primitives (CRC, boot mailbox/traits,
/// Multibus wire envelope), re-exported from `bare-commons`.
///
/// Source: `bare-commons` crate (`crc`, `boot`, `multibus_wire` modules);
/// see `openspec/changes/extract-bare-commons/design.md`.
pub use bare_commons::{boot, crc, multibus_wire};

pub const HEADER: [u8; 2] = [0x01, 0x88];
pub const TRAILER: [u8; 2] = [0x99, 0x03];
pub const MAX_FRAME_BYTES: usize = 1024;

/// Boot magic tokens and mailbox constants, canonical in
/// `bare_commons::boot` and re-exported here so existing
/// `bareboot_protocol::REQUEST_*` paths keep working.
///
/// Source: `bare-commons/src/boot.rs` (formerly this file).
pub use bare_commons::boot::{
    BAREBOOT_MAGIC, CAN_ADMIN_REBOOT_ID, CAN_CMD_REBOOT, I2C_CMD_ENTER_BOOTLOADER, REQUEST_APP,
    REQUEST_BOOTLOADER, REQUEST_CANBOOT, REQUEST_START_APP, SERIAL_BL_REQ,
    SOFT_RESET_MAILBOX_ADDR, SoftResetMailbox,
};

/// Seed used by Katapult flashtool for 6-byte CAN UUID derivation from silicon UID.
pub const KATAPULT_UUID_SEED: u64 = 0xA162_31A7;

/// MIPI I3C Common Command Codes (CCC) and defining bytes, canonical in
/// `bare_commons::boot::ccc` and re-exported here.
///
/// Source: `bare-commons/src/boot.rs` (formerly this file).
pub mod ccc {
    pub use bare_commons::boot::ccc::*;
}

pub const I3C_BROADCAST_ADDR: u8 = ccc::I3C_BROADCAST_ADDR;
pub const CCC_BCAST_ENTDAA: u8 = ccc::BCAST_ENTDAA;
pub const CCC_BCAST_RSTACT: u8 = ccc::BCAST_RSTACT;
pub const CCC_DIRECT_RSTACT: u8 = ccc::DIRECT_RSTACT;
pub const CCC_DIRECT_SETDASA: u8 = ccc::DIRECT_SETDASA;
pub const RSTACT_DEF_TGT_RESET: u8 = ccc::RSTACT_DEF_TGT_RESET;

pub mod commands {
    pub const CONNECT: u8 = 0x11;
    pub const RX_BLOCK: u8 = 0x12;
    pub const RX_EOF: u8 = 0x13;
    pub const REQ_BLOCK: u8 = 0x14;
    pub const COMPLETE: u8 = 0x15;
    pub const GET_CANBUS_ID: u8 = 0x16;
    /// Diagnostic: report commit state + app CRC (host debug).
    pub const DIAG: u8 = 0x17;
    /// Incremental OTA: compare flash page CRC32 against expected; skip page on match.
    pub const SECTOR_CHECK: u8 = 0x18;
}

pub mod responses {
    pub const ACK: u8 = 0xa0;
    pub const NACK: u8 = 0xf1;
    pub const COMMAND_ERROR: u8 = 0xf2;
    pub const COMMAND_BUSY: u8 = 0xf3;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolError {
    BufferTooSmall,
    PayloadNotWordAligned,
    WordCountTooLarge,
    InvalidFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameParse {
    NeedMore,
    Invalid { drop: usize },
    Complete {
        frame_len: usize,
        command: u8,
        word_count: usize,
        payload_offset: usize,
    },
}

/// CRC16-CCITT and CRC32-IEEE helpers, canonical in `bare_commons::crc`
/// and re-exported here so existing `bareboot_protocol::crc*` paths keep
/// working.
///
/// Source: `bare-commons/src/crc.rs` (formerly this file).
pub use bare_commons::crc::{crc16_ccitt, crc32, crc32_ieee, crc32_update};

pub fn scan(buf: &[u8]) -> FrameParse {
    // Find a Katapult header. Anything before it cannot be part of a frame.
    let Some(header_pos) = find_header(buf) else {
        // Keep a single trailing partial header byte available.
        if buf.last() == Some(&HEADER[0]) {
            return FrameParse::NeedMore;
        }
        return FrameParse::Invalid { drop: buf.len() };
    };

    if header_pos != 0 {
        return FrameParse::Invalid {
            drop: header_pos,
        };
    }

    if buf.len() < 4 {
        return FrameParse::NeedMore;
    }

    let word_count = buf[3] as usize;
    let frame_len = 4 + word_count * 4 + 4;
    if frame_len < 8 || frame_len > MAX_FRAME_BYTES {
        return FrameParse::Invalid { drop: 1 };
    }
    if buf.len() < frame_len {
        return FrameParse::NeedMore;
    }

    // CRC is over command byte, length byte, and payload.
    let crc_input_len = 2 + word_count * 4;
    let calculated = crc16_ccitt(&buf[2..2 + crc_input_len]);
    let received = u16::from_le_bytes([buf[frame_len - 4], buf[frame_len - 3]]);
    if calculated != received {
        return FrameParse::Invalid { drop: 1 };
    }

    if buf[frame_len - 2] != TRAILER[0] || buf[frame_len - 1] != TRAILER[1] {
        return FrameParse::Invalid { drop: 1 };
    }

    FrameParse::Complete {
        frame_len,
        command: buf[2],
        word_count,
        payload_offset: 4,
    }
}

fn find_header(buf: &[u8]) -> Option<usize> {
    buf.windows(2)
        .position(|window| window == HEADER)
}

pub fn encode_frame(command: u8, payload: &[u8], out: &mut [u8]) -> Result<usize, ProtocolError> {
    if payload.len() % 4 != 0 {
        return Err(ProtocolError::PayloadNotWordAligned);
    }
    let word_count = payload.len() / 4;
    if word_count > u8::MAX as usize {
        return Err(ProtocolError::WordCountTooLarge);
    }
    let frame_len = 4 + payload.len() + 4;
    if frame_len > MAX_FRAME_BYTES {
        return Err(ProtocolError::WordCountTooLarge);
    }
    if out.len() < frame_len {
        return Err(ProtocolError::BufferTooSmall);
    }

    out[0] = HEADER[0];
    out[1] = HEADER[1];
    out[2] = command;
    out[3] = word_count as u8;
    out[4..4 + payload.len()].copy_from_slice(payload);

    let crc = crc16_ccitt(&out[2..2 + 2 + payload.len()]);
    out[4 + payload.len()] = (crc & 0xff) as u8;
    out[5 + payload.len()] = (crc >> 8) as u8;
    out[6 + payload.len()] = TRAILER[0];
    out[7 + payload.len()] = TRAILER[1];

    Ok(frame_len)
}

pub fn read_u32_le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

pub fn write_u32_le(data: &mut [u8], offset: usize, value: u32) {
    let bytes = value.to_le_bytes();
    data[offset..offset + 4].copy_from_slice(&bytes);
}

/// Build the variable payload returned by CONNECT.
///
/// The buffer must have room for 16 fixed bytes plus MCU and version strings,
/// each rounded up to a multiple of four bytes.
pub fn build_connect_payload(
    command: u8,
    protocol_version: u32,
    app_base: u32,
    block_size: u32,
    mcu_type: &[u8],
    software_version: &[u8],
    out: &mut [u8],
) -> Result<usize, ProtocolError> {
    let mcu_words = (mcu_type.len() + 3) / 4;
    let version_words = (software_version.len() + 3) / 4;
    let payload_len = (5 + mcu_words + version_words) * 4;
    if out.len() < payload_len {
        return Err(ProtocolError::BufferTooSmall);
    }

    // The frame payload begins with the little-endian command-derived word.
    // Protocol leaves orig_command in the first word.
    write_u32_le(out, 0, command as u32);
    write_u32_le(out, 4, protocol_version);
    write_u32_le(out, 8, app_base);
    write_u32_le(out, 12, block_size);

    let mut pos = 16;
    out[pos..pos + mcu_type.len()].copy_from_slice(mcu_type);
    pos += mcu_words * 4;
    out[pos..pos + software_version.len()].copy_from_slice(software_version);
    let _ = pos;
    Ok(payload_len)
}

#[inline]
fn fasthash_mix(mut h: u64) -> u64 {
    h ^= h >> 23;
    h = h.wrapping_mul(0x2127_599b_f432_5c37);
    h ^= h >> 47;
    h
}

/// 64-bit FastHash by Zilong Tan, matching Katapult flashtool.
pub fn fasthash64(buf: &[u8], seed: u64) -> u64 {
    const M: u64 = 0x8803_55f2_1e6d_1965;
    let len = buf.len();
    let mut h = seed ^ (len as u64).wrapping_mul(M);

    let chunks = buf.chunks_exact(8);
    let remainder = chunks.remainder();
    for chunk in chunks {
        let v = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        h ^= fasthash_mix(v);
        h = h.wrapping_mul(M);
    }

    let mut v = 0u64;
    match remainder.len() {
        7 => {
            v ^= (remainder[6] as u64) << 48;
            v ^= (remainder[5] as u64) << 40;
            v ^= (remainder[4] as u64) << 32;
            v ^= (remainder[3] as u64) << 24;
            v ^= (remainder[2] as u64) << 16;
            v ^= (remainder[1] as u64) << 8;
            v ^= remainder[0] as u64;
            h ^= fasthash_mix(v);
            h = h.wrapping_mul(M);
        }
        6 => {
            v ^= (remainder[5] as u64) << 40;
            v ^= (remainder[4] as u64) << 32;
            v ^= (remainder[3] as u64) << 24;
            v ^= (remainder[2] as u64) << 16;
            v ^= (remainder[1] as u64) << 8;
            v ^= remainder[0] as u64;
            h ^= fasthash_mix(v);
            h = h.wrapping_mul(M);
        }
        5 => {
            v ^= (remainder[4] as u64) << 32;
            v ^= (remainder[3] as u64) << 24;
            v ^= (remainder[2] as u64) << 16;
            v ^= (remainder[1] as u64) << 8;
            v ^= remainder[0] as u64;
            h ^= fasthash_mix(v);
            h = h.wrapping_mul(M);
        }
        4 => {
            v ^= (remainder[3] as u64) << 24;
            v ^= (remainder[2] as u64) << 16;
            v ^= (remainder[1] as u64) << 8;
            v ^= remainder[0] as u64;
            h ^= fasthash_mix(v);
            h = h.wrapping_mul(M);
        }
        3 => {
            v ^= (remainder[2] as u64) << 16;
            v ^= (remainder[1] as u64) << 8;
            v ^= remainder[0] as u64;
            h ^= fasthash_mix(v);
            h = h.wrapping_mul(M);
        }
        2 => {
            v ^= (remainder[1] as u64) << 8;
            v ^= remainder[0] as u64;
            h ^= fasthash_mix(v);
            h = h.wrapping_mul(M);
        }
        1 => {
            v ^= remainder[0] as u64;
            h ^= fasthash_mix(v);
            h = h.wrapping_mul(M);
        }
        _ => {}
    }

    fasthash_mix(h)
}

/// Derive 6-byte Katapult CAN UUID from silicon UID using FastHash64 and seed 0xA16231A7.
pub fn katapult_can_uuid(uid: &[u8]) -> [u8; 6] {
    let hash = fasthash64(uid, KATAPULT_UUID_SEED);
    let bytes = hash.to_le_bytes();
    let mut uuid = [0u8; 6];
    uuid.copy_from_slice(&bytes[..6]);
    uuid
}

/// Deterministic fallback 7-bit bus address from silicon UID registers: 0x10 + ((UID[0] ^ UID[1] ^ UID[2]) & 0x3F).
pub fn fallback_address(uid: &[u32; 3]) -> u8 {
    (0x10 + ((uid[0] ^ uid[1] ^ uid[2]) & 0x3F)) as u8
}
