//! Allocation-free, resynchronising frame framer.
//!
//! The same state machine feeds the device server's non-blocking read path,
//! the host session and the WASM WebSerial adapter. It only writes bytes into
//! a caller-supplied scratch frame, so it works without `alloc`.

use crate::codec::{
    crc16_ccitt, decode_frame, PROTOCOL_VERSION, PT_CRC_LEN, PT_HEADER_LEN,
    PT_MAX_PAYLOAD, PT_OVERHEAD, PT_SYNC, MAX_FRAME_LEN,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FramerState {
    /// Waiting for the `0xA5` sync byte.
    Idle,
    /// Header byte count already consumed.
    Header(usize),
    /// Payload + CRC position within the current frame.
    Payload { len: usize, pos: usize },
}

/// Incremental frame decoder that resynchronises on [`PT_SYNC`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PassthroughFramer {
    state: FramerState,
}

impl PassthroughFramer {
    /// Create an empty framer in the resynchronising state.
    pub const fn new() -> Self {
        Self {
            state: FramerState::Idle,
        }
    }

    /// Discard any partially received frame.
    pub fn reset(&mut self) {
        self.state = FramerState::Idle;
    }

    /// Push one byte; returns the total frame length once a complete,
    /// CRC-valid frame sits in `out`.
    ///
    /// Invalid frames are silently dropped and the framer resynchronises on
    /// the next `0xA5`. Bytes before a sync byte are ignored (CDC noise,
    /// bootloader banner text, stale datagram fragments).
    pub fn push_byte(&mut self, byte: u8, out: &mut [u8; MAX_FRAME_LEN]) -> Option<usize> {
        // Bytes at index 0 are only written in the Idle state; advance is
        // guarded so `out` is always large enough for a complete frame.
        match self.state {
            FramerState::Idle => {
                if byte == PT_SYNC {
                    out[0] = byte;
                    self.state = FramerState::Header(1);
                }
                None
            }
            FramerState::Header(pos) => {
                out[pos] = byte;
                if pos + 1 == PT_HEADER_LEN {
                    let len = u16::from_le_bytes([out[7], out[8]]) as usize;
                    if out[1] != PROTOCOL_VERSION || len > PT_MAX_PAYLOAD {
                        self.reset();
                        return None;
                    }
                    self.state = FramerState::Payload { len, pos: 0 };
                } else {
                    self.state = FramerState::Header(pos + 1);
                }
                None
            }
            FramerState::Payload { len, pos } => {
                let index = PT_HEADER_LEN + pos;
                out[index] = byte;
                if pos + 1 == len + PT_CRC_LEN {
                    self.state = FramerState::Idle;
                    let total = PT_OVERHEAD + len;
                    let crc = u16::from_le_bytes([out[PT_HEADER_LEN + len], out[PT_HEADER_LEN + len + 1]]);
                    if crc16_ccitt(&out[..PT_HEADER_LEN + len]) == crc {
                        // Double-check via the shared decoder so the framer
                        // cannot drift from the codec rules.
                        decode_frame(&out[..total]).ok().map(|_| total)
                    } else {
                        None
                    }
                } else {
                    self.state = FramerState::Payload {
                        len,
                        pos: pos + 1,
                    };
                    None
                }
            }
        }
    }

    /// Push a byte slice and invoke `on_frame` once per complete valid frame.
    pub fn push_bytes<F: FnMut(&[u8])>(&mut self, bytes: &[u8], mut on_frame: F) {
        let mut scratch = [0u8; MAX_FRAME_LEN];
        for &byte in bytes {
            if let Some(len) = self.push_byte(byte, &mut scratch) {
                on_frame(&scratch[..len]);
            }
        }
    }
}

impl Default for PassthroughFramer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{encode_frame, Frame, FrameError, OP_READ, OP_RAW_WRITE, StatusCode};

    fn frame(opcode: u8, payload: &[u8]) -> [u8; MAX_FRAME_LEN] {
        let mut bytes = [0u8; MAX_FRAME_LEN];
        encode_frame(&Frame::request(opcode, 0, 0x20, 0, payload), &mut bytes).unwrap();
        bytes
    }

    #[test]
    fn resyncs_across_noise_and_delivers_frames() {
        let first = frame(OP_RAW_WRITE, &[1, 2, 3]);
        let second = frame(OP_READ, &[0u8; 4]);
        let mut bytes = std::vec![0x00, 0x11, 0x22];
        bytes.extend_from_slice(&first[..PT_HEADER_LEN + 3]); // truncated: CRC bytes missing
        bytes.extend_from_slice(&[0x00, 0x00]); // stand-in for the missing CRC
        bytes.extend_from_slice(&second[..PT_OVERHEAD + 4]);
        // The corrupt frame must be dropped; the following valid one delivered.
        let mut framer = PassthroughFramer::new();
        let mut delivered = std::vec![];
        framer.push_bytes(&bytes, |f| delivered.push(f.to_vec()));
        assert_eq!(delivered.len(), 1);
        assert_eq!(decode_frame(&delivered[0]).unwrap().opcode, OP_READ);

        let mut complete = std::vec![];
        complete.extend_from_slice(&first[..PT_OVERHEAD + 3]);
        complete.extend_from_slice(&second[..PT_OVERHEAD + 4]);
        let mut framer = PassthroughFramer::new();
        let mut delivered = std::vec![];
        framer.push_bytes(&complete, |f| delivered.push(f.to_vec()));
        assert_eq!(delivered.len(), 2);
        assert_eq!(decode_frame(&delivered[0]).unwrap().opcode, OP_RAW_WRITE);
        assert_eq!(decode_frame(&delivered[1]).unwrap().opcode, OP_READ);
    }

    #[test]
    fn rejects_bad_crc_and_resets() {
        let mut bad = frame(OP_READ, &[1]);
        bad[PT_HEADER_LEN] ^= 0xFF;
        let mut framer = PassthroughFramer::new();
        let mut out = [0u8; MAX_FRAME_LEN];
        let mut delivered = 0;
        for &byte in &bad[..PT_OVERHEAD + 1] {
            if framer.push_byte(byte, &mut out).is_some() {
                delivered += 1;
            }
        }
        assert_eq!(delivered, 0);

        let good = frame(OP_READ, &[1]);
        let mut framer = PassthroughFramer::new();
        let mut delivered = 0;
        for &byte in &good[..PT_OVERHEAD + 1] {
            if framer.push_byte(byte, &mut out).is_some() {
                delivered += 1;
                assert_eq!(
                    decode_frame(&out[..PT_OVERHEAD + 1]).unwrap().status(),
                    StatusCode::Ok
                );
            }
        }
        assert_eq!(delivered, 1);
        // `frame` encodes a request; its `hi` byte is zero, which decodes as Ok.
        assert_eq!(decode_frame(&good[..PT_OVERHEAD + 1]).unwrap().payload, &[1]);
    }

    #[test]
    fn invalid_version_and_oversize_length_are_dropped() {
        let mut bytes = frame(OP_READ, &[1]);
        bytes[1] = 0x01; // v1 version must be rejected
        let mut framer = PassthroughFramer::new();
        let mut out = [0u8; MAX_FRAME_LEN];
        for &byte in &bytes[..PT_OVERHEAD + 1] {
            assert!(framer.push_byte(byte, &mut out).is_none());
        }
        let mut bytes = frame(OP_READ, &[1]);
        let oversize = (PT_MAX_PAYLOAD as u16 + 1).to_le_bytes();
        bytes[7] = oversize[0];
        bytes[8] = oversize[1];
        for &byte in &bytes[..PT_HEADER_LEN] {
            assert!(framer.push_byte(byte, &mut out).is_none());
        }
        assert_eq!(
            decode_frame(&frame(OP_READ, &[1])[..PT_HEADER_LEN]).err(),
            Some(FrameError::ShortFrame)
        );
    }
}
