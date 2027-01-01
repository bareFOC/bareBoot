//! UART Multibus addressed-envelope wire protocol (new in uart-multibus-transport).
//!
//! Wire format: `[0x55][0xA5][ADDR][CTRL][LEN_LO][LEN_HI][PAYLOAD..][CRC16-LE]`
//! where CTRL[7:4] is the channel (0 = control/discovery, 1 = bareBoot
//! Katapult payload, 2 = app `barefoc-multibus` payload), CTRL bit0 is DIR
//! (1 = node -> host) and bit1 ACK_REQ is reserved in v1. The CRC16 is the
//! existing Katapult CRC16-CCITT variant ([`crate::crc16_ccitt`]) computed
//! over `ADDR..PAYLOAD`.
//!
//! This module is the single shared implementation of the byte-fed envelope
//! parser used by both the bootloader transport (`bareboot-framing`) and the
//! application target (`barefoc-stm32`): divergent copies would drift on
//! exactly the resync edge cases that matter (design D-A in
//! `openspec/changes/uart-multibus-transport/design.md`).
//!
//! References: `reports/uart_multibus_transport_assessment.md` sections 3-5
//! (envelope, streaming-skip framer, discovery opcodes, baud tiers).

use crate::{crc16_ccitt, ProtocolError, KATAPULT_UUID_SEED};

/// Two-byte envelope preamble. `0x55` gives clean alternating edges.
pub const ENVELOPE_PREAMBLE: [u8; 2] = [0x55, 0xA5];

/// ADDR value for a node with no session address assigned yet.
pub const ADDR_UNASSIGNED: u8 = 0x00;
/// ADDR value received by every node (control/discovery only).
pub const ADDR_BROADCAST: u8 = 0xFF;
/// Lowest valid session address.
pub const ADDR_SESSION_MIN: u8 = 0x01;
/// Highest valid session address.
pub const ADDR_SESSION_MAX: u8 = 0x7F;
/// Lowest address in the provisionable space (the I2C `0x08..=0x77` space).
pub const PROVISION_ADDR_MIN: u8 = 0x08;
/// Highest address in the provisionable space.
pub const PROVISION_ADDR_MAX: u8 = 0x77;

/// `true` when `addr` is a usable session address (`0x01..=0x7F`).
pub const fn is_session_addr(addr: u8) -> bool {
    addr >= ADDR_SESSION_MIN && addr <= ADDR_SESSION_MAX
}

/// `true` when `addr` is in the provisionable space (`0x08..=0x77`).
pub const fn is_provision_addr(addr: u8) -> bool {
    addr >= PROVISION_ADDR_MIN && addr <= PROVISION_ADDR_MAX
}

/// Maximum envelope payload length on the wire.
pub const MAX_ENVELOPE_PAYLOAD: usize = 512;
/// Channel-1 (bareBoot) payloads are Katapult frames, capped at
/// [`crate::MAX_FRAME_BYTES`].
pub const MAX_CHANNEL1_PAYLOAD: usize = crate::MAX_FRAME_BYTES;
/// Maximum total envelope frame size (preamble + header + payload + CRC).
pub const MAX_ENVELOPE_FRAME_BYTES: usize = 2 + 4 + MAX_ENVELOPE_PAYLOAD + 2;

/// CTRL channel 0: control/discovery (see [`control`]).
pub const CHANNEL_CONTROL: u8 = 0;
/// CTRL channel 1: bareBoot Katapult payload (byte-identical inner frame).
pub const CHANNEL_BAREBOOT: u8 = 1;
/// CTRL channel 2: app `barefoc-multibus` register payload.
pub const CHANNEL_APP: u8 = 2;

/// CTRL bit0: set on node -> host frames.
pub const CTRL_DIR: u8 = 0x01;
/// CTRL bit1: ACK request, reserved in v1 (must be sent as 0).
pub const CTRL_ACK_REQ: u8 = 0x02;

/// Build a CTRL byte from a channel and the DIR bit.
pub const fn ctrl(channel: u8, dir: bool) -> u8 {
    ((channel & 0x0F) << 4) | if dir { CTRL_DIR } else { 0 }
}

/// Extract the channel nibble from a CTRL byte.
pub const fn ctrl_channel(ctrl: u8) -> u8 {
    ctrl >> 4
}

/// Extract the DIR bit from a CTRL byte.
pub const fn ctrl_dir(ctrl: u8) -> bool {
    ctrl & CTRL_DIR != 0
}

/// Discovery-tier (boot) baud. Every node boots at this baud; a reset always
/// returns here, which is what makes stock-tool recovery possible.
pub const BOOT_BAUD: u32 = 115_200;
/// Default operating-tier baud (push-pull unicast).
pub const OPERATING_BAUD: u32 = 1_000_000;
/// Opt-in maximum operating-tier baud.
pub const MAX_BAUD: u32 = 2_000_000;
/// Silence (ms) that must precede a raw-mode latch attempt (guard 1 of the
/// dual-mode receiver; see `bareboot-framing::UartMultibusTransport`).
pub const RAW_LATCH_MIN_SILENCE_MS: u32 = 5;
/// Time (ms) a node may sit at a switched baud without a valid envelope
/// before reverting to [`BOOT_BAUD`].
pub const BAUD_REVERT_WINDOW_MS: u32 = 2_000;
/// Fixed commit delay (ms) between a SET_BAUD decision (and any unicast
/// ACK at the old baud) and the actual baud switch.
pub const BAUD_COMMIT_DELAY_MS: u32 = 5;

/// Derive the 64-bit discovery `node_uid` from a node's factory UID bytes.
/// Uses the same FastHash64 Katapult seed as the CAN UUID derivation so a
/// node's identity is stable across transports.
pub fn node_uid_from_uid(uid: &[u8]) -> u64 {
    crate::fasthash64(uid, KATAPULT_UUID_SEED)
}

/// Incremental CRC16-CCITT update (one byte), matching [`crc16_ccitt`].
fn crc16_update(mut crc: u16, byte: u8) -> u16 {
    let mut data = byte ^ (crc & 0xff) as u8;
    data ^= data << 4;
    crc = (((data as u16) << 8) | (crc >> 8))
        ^ (((data as u16) >> 4) ^ ((data as u16) << 3));
    crc
}

/// Encode one envelope frame into `out`; returns the frame length.
///
/// Fails with [`ProtocolError::InvalidFrame`] when the payload exceeds the
/// 512-byte wire/channel-1 cap.
pub fn encode_envelope(
    addr: u8,
    ctrl_byte: u8,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize, ProtocolError> {
    if payload.len() > MAX_ENVELOPE_PAYLOAD
        || (ctrl_channel(ctrl_byte) == CHANNEL_BAREBOOT && payload.len() > MAX_CHANNEL1_PAYLOAD)
    {
        return Err(ProtocolError::InvalidFrame);
    }
    let frame_len = 6 + payload.len() + 2;
    if out.len() < frame_len {
        return Err(ProtocolError::BufferTooSmall);
    }
    out[0] = ENVELOPE_PREAMBLE[0];
    out[1] = ENVELOPE_PREAMBLE[1];
    out[2] = addr;
    out[3] = ctrl_byte;
    out[4..6].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    out[6..6 + payload.len()].copy_from_slice(payload);
    let crc = crc16_ccitt(&out[2..6 + payload.len()]);
    out[6 + payload.len()..8 + payload.len()].copy_from_slice(&crc.to_le_bytes());
    Ok(frame_len)
}

/// Result of scanning a buffered byte stream for one envelope frame
/// (host-side helper mirroring [`crate::scan`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeParse {
    NeedMore,
    Invalid { drop: usize },
    Complete {
        frame_len: usize,
        addr: u8,
        ctrl: u8,
        payload_len: usize,
        payload_offset: usize,
    },
}

/// Scan `buf` for a complete envelope frame at its start (dropping leading
/// garbage via `Invalid { drop }`, like [`crate::scan`]).
pub fn scan_envelope(buf: &[u8]) -> EnvelopeParse {
    let Some(pos) = buf
        .windows(2)
        .position(|w| w == ENVELOPE_PREAMBLE)
    else {
        if buf.last() == Some(&ENVELOPE_PREAMBLE[0]) {
            return EnvelopeParse::NeedMore;
        }
        return EnvelopeParse::Invalid { drop: buf.len() };
    };
    if pos != 0 {
        return EnvelopeParse::Invalid { drop: pos };
    }
    if buf.len() < 6 {
        return EnvelopeParse::NeedMore;
    }
    let payload_len = u16::from_le_bytes([buf[4], buf[5]]) as usize;
    if payload_len > MAX_ENVELOPE_PAYLOAD
        || (ctrl_channel(buf[3]) == CHANNEL_BAREBOOT && payload_len > MAX_CHANNEL1_PAYLOAD)
    {
        return EnvelopeParse::Invalid { drop: 1 };
    }
    let frame_len = 6 + payload_len + 2;
    if buf.len() < frame_len {
        return EnvelopeParse::NeedMore;
    }
    let calculated = crc16_ccitt(&buf[2..6 + payload_len]);
    let received = u16::from_le_bytes([buf[frame_len - 2], buf[frame_len - 1]]);
    if calculated != received {
        return EnvelopeParse::Invalid { drop: 1 };
    }
    EnvelopeParse::Complete {
        frame_len,
        addr: buf[2],
        ctrl: buf[3],
        payload_len,
        payload_offset: 6,
    }
}

/// Byte-fed envelope parser state machine.
///
/// States: Hunt (`0x55`) -> Sync (`0xA5`) -> Header (ADDR/CTRL/LEN) ->
/// Payload (buffered, only for our address or broadcast) or Skip (pure LEN
/// counter for foreign frames, payload + CRC bytes discarded without
/// buffering) -> CrcLo -> CrcHi. In Sync, a further `0x55` stays in Sync so
/// a trailing `0x55` from prior traffic (`0x55 0x55 0xA5`) cannot eat the
/// next frame. After `idle_timeout_ms` of silence a partial frame is
/// dropped and hunting resumes; `idle_timeout_ms == 0` disables the timeout.
pub struct EnvelopeParser {
    own_addr: u8,
    state: EnvelopeParserState,
    addr: u8,
    ctrl_byte: u8,
    len_lo: u8,
    header_pos: u8,
    buffered: bool,
    payload_len: usize,
    payload_pos: usize,
    payload: [u8; MAX_ENVELOPE_PAYLOAD],
    crc: u16,
    crc_lo: u8,
    skip_remaining: usize,
    idle_ms: u32,
    idle_timeout_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeParserState {
    Hunt,
    Sync,
    Header,
    Payload,
    CrcLo,
    CrcHi,
    Skip,
}

/// Event returned by [`EnvelopeParser::feed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeEvent {
    /// Byte consumed, no completed frame yet.
    None,
    /// A complete, CRC-valid frame for this node (or broadcast) is in
    /// `addr()`/`ctrl()`/`payload()`. Copy it out before feeding more bytes.
    Frame,
    /// A foreign frame was skipped by LEN counting (not buffered, no CRC).
    Skipped,
    /// A buffered frame failed its CRC check and was dropped.
    CrcError,
    /// LEN exceeded the wire (or channel-1) cap; parser re-hunted.
    BadLength,
}

impl EnvelopeParser {
    pub const fn new(own_addr: u8, idle_timeout_ms: u32) -> Self {
        Self {
            own_addr,
            state: EnvelopeParserState::Hunt,
            addr: 0,
            ctrl_byte: 0,
            len_lo: 0,
            header_pos: 0,
            buffered: false,
            payload_len: 0,
            payload_pos: 0,
            payload: [0; MAX_ENVELOPE_PAYLOAD],
            crc: 0xFFFF,
            crc_lo: 0,
            skip_remaining: 0,
            idle_ms: 0,
            idle_timeout_ms,
        }
    }

    /// The address this parser accepts as its own (besides broadcast).
    pub fn own_addr(&self) -> u8 {
        self.own_addr
    }

    /// Change the own address (e.g. after channel-0 ASSIGN_ADDR).
    pub fn set_own_addr(&mut self, addr: u8) {
        self.own_addr = addr;
    }

    pub fn state(&self) -> EnvelopeParserState {
        self.state
    }

    /// `true` when hunting for the next preamble (not mid-frame).
    pub fn is_hunting(&self) -> bool {
        self.state == EnvelopeParserState::Hunt
    }

    /// Address of the most recently completed/skipped frame header.
    pub fn addr(&self) -> u8 {
        self.addr
    }

    /// CTRL byte of the most recently completed/skipped frame header.
    pub fn ctrl(&self) -> u8 {
        self.ctrl_byte
    }

    /// Declared payload length of the most recent frame header.
    pub fn payload_len(&self) -> usize {
        self.payload_len
    }

    /// Buffered payload of the last completed frame (empty while skipping).
    /// Valid after [`EnvelopeEvent::Frame`] until the next frame completes.
    pub fn payload(&self) -> &[u8] {
        &self.payload[..self.payload_pos.min(MAX_ENVELOPE_PAYLOAD)]
    }

    /// Drop any partial frame and return to hunting.
    pub fn reset(&mut self) {
        self.state = EnvelopeParserState::Hunt;
        self.header_pos = 0;
        self.payload_pos = 0;
        self.skip_remaining = 0;
        self.idle_ms = 0;
    }

    /// 1 ms tick: after `idle_timeout_ms` of silence, drop a partial frame.
    pub fn on_tick_1ms(&mut self) {
        if self.idle_timeout_ms == 0 {
            return;
        }
        self.idle_ms = self.idle_ms.saturating_add(1);
        if self.idle_ms >= self.idle_timeout_ms && self.state != EnvelopeParserState::Hunt {
            self.reset();
        }
    }

    /// Feed one received byte.
    pub fn feed(&mut self, byte: u8) -> EnvelopeEvent {
        self.idle_ms = 0;
        match self.state {
            EnvelopeParserState::Hunt => {
                if byte == ENVELOPE_PREAMBLE[0] {
                    self.state = EnvelopeParserState::Sync;
                }
                EnvelopeEvent::None
            }
            EnvelopeParserState::Sync => {
                if byte == ENVELOPE_PREAMBLE[1] {
                    self.state = EnvelopeParserState::Header;
                    self.header_pos = 0;
                    self.crc = 0xFFFF;
                } else if byte == ENVELOPE_PREAMBLE[0] {
                    // 0x55 in Sync stays in Sync (trailing 0x55 rule).
                    self.state = EnvelopeParserState::Sync;
                } else {
                    self.state = EnvelopeParserState::Hunt;
                }
                EnvelopeEvent::None
            }
            EnvelopeParserState::Header => {
                match self.header_pos {
                    0 => {
                        self.addr = byte;
                        self.buffered = byte == self.own_addr || byte == ADDR_BROADCAST;
                    }
                    1 => self.ctrl_byte = byte,
                    2 => self.len_lo = byte,
                    _ => {
                        let len = u16::from_le_bytes([self.len_lo, byte]) as usize;
                        self.payload_len = len;
                        if self.buffered {
                            // ADDR/CTRL/LEN_LO already folded in above; only
                            // LEN_HI remains.
                            self.crc = crc16_update(self.crc, byte);
                        }
                        if len > MAX_ENVELOPE_PAYLOAD
                            || (self.buffered
                                && ctrl_channel(self.ctrl_byte) == CHANNEL_BAREBOOT
                                && len > MAX_CHANNEL1_PAYLOAD)
                        {
                            self.reset();
                            return EnvelopeEvent::BadLength;
                        }
                        self.payload_pos = 0;
                        if self.buffered {
                            self.state = if len == 0 {
                                EnvelopeParserState::CrcLo
                            } else {
                                EnvelopeParserState::Payload
                            };
                        } else {
                            self.skip_remaining = len + 2;
                            self.state = EnvelopeParserState::Skip;
                        }
                        return EnvelopeEvent::None;
                    }
                }
                if self.buffered && self.header_pos < 3 {
                    // ADDR/CTRL/LEN_LO feed the CRC as they arrive (LEN_HI is
                    // folded in bulk above once the length is known).
                    let b = match self.header_pos {
                        0 => self.addr,
                        1 => self.ctrl_byte,
                        _ => self.len_lo,
                    };
                    self.crc = crc16_update(self.crc, b);
                }
                self.header_pos += 1;
                EnvelopeEvent::None
            }
            EnvelopeParserState::Payload => {
                self.payload[self.payload_pos] = byte;
                self.payload_pos += 1;
                self.crc = crc16_update(self.crc, byte);
                if self.payload_pos >= self.payload_len {
                    self.state = EnvelopeParserState::CrcLo;
                }
                EnvelopeEvent::None
            }
            EnvelopeParserState::Skip => {
                self.skip_remaining = self.skip_remaining.saturating_sub(1);
                if self.skip_remaining == 0 {
                    self.state = EnvelopeParserState::Hunt;
                    EnvelopeEvent::Skipped
                } else {
                    EnvelopeEvent::None
                }
            }
            EnvelopeParserState::CrcLo => {
                self.crc_lo = byte;
                self.state = EnvelopeParserState::CrcHi;
                EnvelopeEvent::None
            }
            EnvelopeParserState::CrcHi => {
                let received = u16::from_le_bytes([self.crc_lo, byte]);
                self.state = EnvelopeParserState::Hunt;
                if received == self.crc {
                    EnvelopeEvent::Frame
                } else {
                    EnvelopeEvent::CrcError
                }
            }
        }
    }
}

/// Channel-0 control/discovery opcodes and payload codecs.
///
/// Payload layouts (first byte is always the opcode):
/// - `DISC_UNMUTE`: `[mode]` — 0 = all unassigned, 1 = all nodes.
/// - `DISC_BRANCH`: `[uid_lo:u64 LE, uid_hi:u64 LE]` (inclusive range).
///   Node reply (DIR=1): `[node_uid:u64 LE, state:u8]`, open-drain.
/// - `ASSIGN_ADDR`: broadcast `[node_uid:u64 LE, new_addr:u8, persist:u8]`.
///   Node reply (DIR=1): `[node_uid:u64 LE, new_addr:u8, status:u8]`
///   (status 0 = ok), push-pull unicast.
/// - `SET_BAUD`: `[baud:u32 LE]`. Broadcast is strictly no-ACK; unicast may
///   ACK (same payload, DIR=1) at the old baud before switching.
/// - `EMERGENCY_SILENCE`: `[addr:u8]` (`0xFF` = all): force UP to floating
///   input and abort any active transmission/session.
/// - `PING`: empty payload. Reply (DIR=1): `[node_uid:u64 LE, state:u8,
///   addr:u8]` — used to verify assignments and baud switches per node.
pub mod control {
    use super::*;

    pub const DISC_UNMUTE: u8 = 0x01;
    pub const DISC_BRANCH: u8 = 0x02;
    pub const ASSIGN_ADDR: u8 = 0x03;
    pub const SET_BAUD: u8 = 0x04;
    pub const EMERGENCY_SILENCE: u8 = 0x05;
    pub const PING: u8 = 0x06;

    /// Discovery-reply `state` value: node is in the bootloader.
    pub const NODE_STATE_BOOTLOADER: u8 = 0;
    /// Discovery-reply `state` value: node is running the application.
    pub const NODE_STATE_APP: u8 = 1;

    fn write_u64_le(out: &mut [u8], offset: usize, value: u64) {
        out[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn read_u64_le(data: &[u8], offset: usize) -> u64 {
        u64::from_le_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ])
    }

    /// Build a `DISC_BRANCH` request payload; returns its length (17).
    pub fn build_disc_branch(uid_lo: u64, uid_hi: u64, out: &mut [u8]) -> Result<usize, ProtocolError> {
        if out.len() < 17 {
            return Err(ProtocolError::BufferTooSmall);
        }
        out[0] = DISC_BRANCH;
        write_u64_le(out, 1, uid_lo);
        write_u64_le(out, 9, uid_hi);
        Ok(17)
    }

    /// Parse a `DISC_BRANCH` request payload into its inclusive UID range.
    pub fn parse_disc_branch(payload: &[u8]) -> Option<(u64, u64)> {
        if payload.len() < 17 || payload[0] != DISC_BRANCH {
            return None;
        }
        Some((read_u64_le(payload, 1), read_u64_le(payload, 9)))
    }

    /// Build a `DISC_BRANCH` reply payload; returns its length (10).
    pub fn build_disc_branch_reply(
        node_uid: u64,
        state: u8,
        out: &mut [u8],
    ) -> Result<usize, ProtocolError> {
        if out.len() < 10 {
            return Err(ProtocolError::BufferTooSmall);
        }
        out[0] = DISC_BRANCH;
        write_u64_le(out, 1, node_uid);
        out[9] = state;
        Ok(10)
    }

    /// Parse a `DISC_BRANCH` reply payload into `(node_uid, state)`.
    pub fn parse_disc_branch_reply(payload: &[u8]) -> Option<(u64, u8)> {
        if payload.len() < 10 || payload[0] != DISC_BRANCH {
            return None;
        }
        Some((read_u64_le(payload, 1), payload[9]))
    }

    /// Build an `ASSIGN_ADDR` request payload; returns its length (11).
    pub fn build_assign_addr(
        node_uid: u64,
        new_addr: u8,
        persist: bool,
        out: &mut [u8],
    ) -> Result<usize, ProtocolError> {
        if out.len() < 11 {
            return Err(ProtocolError::BufferTooSmall);
        }
        out[0] = ASSIGN_ADDR;
        write_u64_le(out, 1, node_uid);
        out[9] = new_addr;
        out[10] = u8::from(persist);
        Ok(11)
    }

    /// Parse an `ASSIGN_ADDR` request payload into `(node_uid, new_addr, persist)`.
    pub fn parse_assign_addr(payload: &[u8]) -> Option<(u64, u8, bool)> {
        if payload.len() < 11 || payload[0] != ASSIGN_ADDR {
            return None;
        }
        Some((read_u64_le(payload, 1), payload[9], payload[10] != 0))
    }

    /// Build an `ASSIGN_ADDR` reply payload; returns its length (11).
    pub fn build_assign_addr_reply(
        node_uid: u64,
        new_addr: u8,
        status: u8,
        out: &mut [u8],
    ) -> Result<usize, ProtocolError> {
        if out.len() < 11 {
            return Err(ProtocolError::BufferTooSmall);
        }
        out[0] = ASSIGN_ADDR;
        write_u64_le(out, 1, node_uid);
        out[9] = new_addr;
        out[10] = status;
        Ok(11)
    }

    /// Parse an `ASSIGN_ADDR` reply payload into `(node_uid, new_addr, status)`.
    pub fn parse_assign_addr_reply(payload: &[u8]) -> Option<(u64, u8, u8)> {
        if payload.len() < 11 || payload[0] != ASSIGN_ADDR {
            return None;
        }
        Some((read_u64_le(payload, 1), payload[9], payload[10]))
    }

    /// Build a `SET_BAUD` payload; returns its length (5).
    pub fn build_set_baud(baud: u32, out: &mut [u8]) -> Result<usize, ProtocolError> {
        if out.len() < 5 {
            return Err(ProtocolError::BufferTooSmall);
        }
        out[0] = SET_BAUD;
        out[1..5].copy_from_slice(&baud.to_le_bytes());
        Ok(5)
    }

    /// Parse a `SET_BAUD` payload into the requested baud.
    pub fn parse_set_baud(payload: &[u8]) -> Option<u32> {
        if payload.len() < 5 || payload[0] != SET_BAUD {
            return None;
        }
        Some(u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]))
    }

    /// Build a `PING` reply payload; returns its length (11).
    pub fn build_ping_reply(
        node_uid: u64,
        state: u8,
        addr: u8,
        out: &mut [u8],
    ) -> Result<usize, ProtocolError> {
        if out.len() < 11 {
            return Err(ProtocolError::BufferTooSmall);
        }
        out[0] = PING;
        write_u64_le(out, 1, node_uid);
        out[9] = state;
        out[10] = addr;
        Ok(11)
    }

    /// Parse a `PING` reply payload into `(node_uid, state, addr)`.
    pub fn parse_ping_reply(payload: &[u8]) -> Option<(u64, u8, u8)> {
        if payload.len() < 11 || payload[0] != PING {
            return None;
        }
        Some((read_u64_le(payload, 1), payload[9], payload[10]))
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::vec::Vec;

    fn feed_all(p: &mut EnvelopeParser, bytes: &[u8]) -> EnvelopeEvent {
        let mut ev = EnvelopeEvent::None;
        for &b in bytes {
            ev = p.feed(b);
        }
        ev
    }

    fn encoded(addr: u8, ctrl_byte: u8, payload: &[u8]) -> ([u8; MAX_ENVELOPE_FRAME_BYTES], usize) {
        let mut out = [0u8; MAX_ENVELOPE_FRAME_BYTES];
        let n = encode_envelope(addr, ctrl_byte, payload, &mut out).unwrap();
        (out, n)
    }

    #[test]
    fn crc16_update_matches_slice_crc() {
        let data: Vec<u8> = (0u8..=255).collect();
        let mut crc = 0xFFFFu16;
        for &b in &data {
            crc = crc16_update(crc, b);
        }
        assert_eq!(crc, crc16_ccitt(&data));
        assert_eq!(crc16_ccitt(&[]), 0xFFFF);
    }

    #[test]
    fn roundtrip_own_frame() {
        let (wire, n) = encoded(0x30, ctrl(CHANNEL_BAREBOOT, false), &[0x01, 0x88, 0x11, 0x00]);
        let mut p = EnvelopeParser::new(0x30, 50);
        assert_eq!(feed_all(&mut p, &wire[..n]), EnvelopeEvent::Frame);
        assert_eq!(p.addr(), 0x30);
        assert_eq!(p.ctrl(), ctrl(CHANNEL_BAREBOOT, false));
        assert_eq!(p.payload(), &[0x01, 0x88, 0x11, 0x00]);
    }

    #[test]
    fn double_preamble_byte_stays_in_sync() {
        // Trailing 0x55 from prior traffic must not eat the next frame:
        // 0x55 0x55 0xA5 ... still locks on.
        let (wire, n) = encoded(0x30, ctrl(CHANNEL_CONTROL, false), &[0x06]);
        let mut p = EnvelopeParser::new(0x30, 50);
        assert_eq!(p.feed(0x55), EnvelopeEvent::None);
        assert_eq!(feed_all(&mut p, &wire[..n]), EnvelopeEvent::Frame);
        assert_eq!(p.payload(), &[0x06]);
    }

    #[test]
    fn foreign_frame_skipped_by_len_over_embedded_preamble() {
        // Payload embeds a fake preamble addressed to us; it must be skipped
        // purely by LEN counting and never surface.
        let mut payload = [0u8; 32];
        payload[0..4].copy_from_slice(&[0x55, 0xA5, 0x30, 0x10]);
        payload[4..8].copy_from_slice(&[0x01, 0x88, 0x12, 0x00]);
        let (wire, n) = encoded(0x31, ctrl(CHANNEL_BAREBOOT, false), &payload);
        let mut p = EnvelopeParser::new(0x30, 50);
        assert_eq!(feed_all(&mut p, &wire[..n]), EnvelopeEvent::Skipped);
        assert!(p.payload().is_empty());
        assert!(p.is_hunting());
        // Our own frame right after still parses.
        let (wire2, n2) = encoded(0x30, ctrl(CHANNEL_CONTROL, false), &[0x06]);
        assert_eq!(feed_all(&mut p, &wire2[..n2]), EnvelopeEvent::Frame);
    }

    #[test]
    fn garbage_resync() {
        let (wire, n) = encoded(0x30, ctrl(CHANNEL_APP, false), &[9, 8, 7]);
        let mut p = EnvelopeParser::new(0x30, 50);
        let garbage = [0x00, 0xFF, 0x55, 0x12, 0xA5, 0x99];
        assert_eq!(feed_all(&mut p, &garbage), EnvelopeEvent::None);
        assert_eq!(feed_all(&mut p, &wire[..n]), EnvelopeEvent::Frame);
        assert_eq!(p.payload(), &[9, 8, 7]);
    }

    #[test]
    fn crc_error_drops_frame_and_resyncs() {
        let (mut wire, n) = encoded(0x30, ctrl(CHANNEL_BAREBOOT, false), &[1, 2, 3, 4]);
        wire[6] ^= 0xFF; // corrupt payload -> outer CRC mismatch
        let mut p = EnvelopeParser::new(0x30, 50);
        assert_eq!(feed_all(&mut p, &wire[..n]), EnvelopeEvent::CrcError);
        let (wire2, n2) = encoded(0x30, ctrl(CHANNEL_CONTROL, false), &[0x06]);
        assert_eq!(feed_all(&mut p, &wire2[..n2]), EnvelopeEvent::Frame);
    }

    #[test]
    fn bad_len_rejected_at_header() {
        // LEN = 513 exceeds the 512 wire cap.
        let mut wire = [0u8; MAX_ENVELOPE_FRAME_BYTES];
        wire[0..2].copy_from_slice(&ENVELOPE_PREAMBLE);
        wire[2] = 0x30;
        wire[3] = ctrl(CHANNEL_APP, false);
        wire[4..6].copy_from_slice(&513u16.to_le_bytes());
        let mut p = EnvelopeParser::new(0x30, 50);
        let mut ev = EnvelopeEvent::None;
        for &b in &wire[..6] {
            ev = p.feed(b);
        }
        assert_eq!(ev, EnvelopeEvent::BadLength);
        assert!(p.is_hunting());
    }

    #[test]
    fn channel1_len_cap_enforced() {
        let payload = [0u8; MAX_CHANNEL1_PAYLOAD + 1];
        let mut out = [0u8; MAX_ENVELOPE_FRAME_BYTES];
        assert!(encode_envelope(0x30, ctrl(CHANNEL_BAREBOOT, false), &payload, &mut out).is_err());
        assert!(encode_envelope(
            0x30,
            ctrl(CHANNEL_BAREBOOT, false),
            &payload[..MAX_CHANNEL1_PAYLOAD],
            &mut out
        )
        .is_ok());
        // A hand-crafted channel-1 frame over MAX_CHANNEL1_PAYLOAD is BadLength at header.
        let mut wire = [0u8; MAX_ENVELOPE_FRAME_BYTES];
        wire[0..2].copy_from_slice(&ENVELOPE_PREAMBLE);
        wire[2] = 0x30;
        wire[3] = ctrl(CHANNEL_BAREBOOT, false);
        wire[4..6].copy_from_slice(&((MAX_CHANNEL1_PAYLOAD + 1) as u16).to_le_bytes());
        let mut p = EnvelopeParser::new(0x30, 50);
        let mut ev = EnvelopeEvent::None;
        for &b in &wire[..6] {
            ev = p.feed(b);
        }
        assert_eq!(ev, EnvelopeEvent::BadLength);
    }

    #[test]
    fn idle_timeout_resyncs_partial_frame() {
        let (wire, n) = encoded(0x30, ctrl(CHANNEL_BAREBOOT, false), &[1, 2, 3, 4]);
        let mut p = EnvelopeParser::new(0x30, 5);
        feed_all(&mut p, &wire[..4]);
        assert!(!p.is_hunting());
        for _ in 0..5 {
            p.on_tick_1ms();
        }
        assert!(p.is_hunting());
        assert_eq!(feed_all(&mut p, &wire[..n]), EnvelopeEvent::Frame);
    }

    #[test]
    fn scan_envelope_roundtrip_and_garbage_drop() {
        let (wire, n) = encoded(0x30, ctrl(CHANNEL_CONTROL, true), &[0x02, 1, 2]);
        match scan_envelope(&wire[..n]) {
            EnvelopeParse::Complete { frame_len, addr, payload_len, payload_offset, .. } => {
                assert_eq!(frame_len, n);
                assert_eq!(addr, 0x30);
                assert_eq!(payload_len, 3);
                assert_eq!(&wire[payload_offset..payload_offset + 3], &[0x02, 1, 2]);
            }
            other => panic!("expected Complete, got {other:?}"),
        }
        // Leading garbage is reported as a drop count, then the frame parses.
        let mut buf = [0u8; MAX_ENVELOPE_FRAME_BYTES + 3];
        buf[0..3].copy_from_slice(&[0xAA, 0xBB, 0xCC]);
        buf[3..3 + n].copy_from_slice(&wire[..n]);
        assert_eq!(scan_envelope(&buf[..3 + n]), EnvelopeParse::Invalid { drop: 3 });
        assert_eq!(scan_envelope(&[0x55]), EnvelopeParse::NeedMore);
        assert_eq!(scan_envelope(&wire[..n - 1]), EnvelopeParse::NeedMore);
    }

    #[test]
    fn control_codecs_roundtrip() {
        let mut buf = [0u8; 32];
        let n = control::build_disc_branch(0x1122_3344_5566_7788, 0x99AA_BBCC_DDEE_FF00, &mut buf).unwrap();
        assert_eq!(
            control::parse_disc_branch(&buf[..n]),
            Some((0x1122_3344_5566_7788, 0x99AA_BBCC_DDEE_FF00))
        );
        let n = control::build_disc_branch_reply(0xDEAD_BEEF_CAFE_F00D, control::NODE_STATE_APP, &mut buf).unwrap();
        assert_eq!(
            control::parse_disc_branch_reply(&buf[..n]),
            Some((0xDEAD_BEEF_CAFE_F00D, control::NODE_STATE_APP))
        );
        let n = control::build_assign_addr(0x1234, 0x42, true, &mut buf).unwrap();
        assert_eq!(control::parse_assign_addr(&buf[..n]), Some((0x1234, 0x42, true)));
        let n = control::build_set_baud(1_000_000, &mut buf).unwrap();
        assert_eq!(control::parse_set_baud(&buf[..n]), Some(1_000_000));
        let n = control::build_ping_reply(0x777, control::NODE_STATE_BOOTLOADER, 0x30, &mut buf).unwrap();
        assert_eq!(
            control::parse_ping_reply(&buf[..n]),
            Some((0x777, control::NODE_STATE_BOOTLOADER, 0x30))
        );
        assert_eq!(control::parse_set_baud(&[0x04, 0x01]), None);
    }

    #[test]
    fn node_uid_derivation_is_deterministic() {
        let a = node_uid_from_uid(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let b = node_uid_from_uid(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let c = node_uid_from_uid(&[12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1]);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn addr_helpers() {
        assert!(is_session_addr(0x01) && is_session_addr(0x7F));
        assert!(!is_session_addr(0x00) && !is_session_addr(0xFF) && !is_session_addr(0x80));
        assert!(is_provision_addr(0x08) && is_provision_addr(0x77));
        assert!(!is_provision_addr(0x07) && !is_provision_addr(0x78));
    }
}
