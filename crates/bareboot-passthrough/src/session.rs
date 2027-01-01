//! Byte-stream-generic host session for protocol v2.
//!
//! `PassthroughSession<IO>` works over any `std::io::Read + std::io::Write`.
//! It scans for `0xA5` instead of assuming aligned frames, validates the CRC,
//! and discards stale/delayed frames whose opcode does not match the request
//! (a critical property on serial links where an old reply can arrive just
//! after a retry).

use std::fmt;
use std::io::{Read, Write};
use std::time::Duration;
use std::vec;
use std::vec::Vec;

use crate::codec::{
    decode_device_manifest, decode_frame, encode_frame, response_opcode, BusDescriptor, BusMode,
    DeviceInfo, Frame, FrameError, ScanMask, StatusCode, BUS_BROADCAST_ALL, BUS_I2C_BASE,
    DEVICE_INFO_LEN, MAX_BUS_DESCRIPTORS, MAX_FRAME_LEN, OP_DISCOVER, OP_ENTER, OP_EXIT,
    OP_GET_INFO, OP_KEEPALIVE, OP_OTA_BEGIN, OP_OTA_COMMIT, OP_OTA_REBOOT, OP_OTA_WRITE, OP_PING,
    OP_READ, OP_SCAN_BUS, OP_SET_BUS_CONFIG, OP_WRITE, PT_HEADER_LEN, PT_MAX_PAYLOAD, PT_OVERHEAD,
    PT_SYNC, SCAN_MASK_LEN,
};

const NODE_ALL: u8 = 0xFF;
/// How many non-matching frames may be drained before giving up.
const MAX_STALE_FRAMES: usize = 8;
/// How many bytes of noise may be skipped while hunting for `0xA5`.
const MAX_RESYNC_BYTES: usize = 256;

/// Errors produced by the host session.
#[derive(Debug)]
pub enum SessionError {
    /// Underlying stream I/O failure.
    Io(std::io::Error),
    /// Frame codec rejection.
    Codec(FrameError),
    /// Device rejected the command with this wire status.
    Status(StatusCode),
    /// A stale or unexpected response opcode was seen too many times.
    UnexpectedOpcode(u8),
    /// The link closed or the retry budget was exhausted.
    Timeout,
    /// A passthrough-only command was issued before `enter()`.
    NotEntered,
}

impl From<std::io::Error> for SessionError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<FrameError> for SessionError {
    fn from(error: FrameError) -> Self {
        Self::Codec(error)
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "passthrough I/O error: {error}"),
            Self::Codec(error) => write!(f, "passthrough frame error: {error}"),
            Self::Status(status) => write!(f, "passthrough status: {status}"),
            Self::UnexpectedOpcode(opcode) => {
                write!(f, "unexpected passthrough response opcode 0x{opcode:02x}")
            }
            Self::Timeout => f.write_str("passthrough response timeout"),
            Self::NotEntered => f.write_str("passthrough session not entered"),
        }
    }
}

impl std::error::Error for SessionError {}

/// Owned copy of a decoded response frame (the wire buffer is reused).
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnedFrame {
    opcode: u8,
    bus: u8,
    node: u8,
    hi: u8,
    lo: u8,
    payload: Vec<u8>,
}

impl OwnedFrame {
    fn status(&self) -> StatusCode {
        StatusCode::from_byte(self.hi)
    }
}

/// Host-side passthrough session over a blocking byte stream.
pub struct PassthroughSession<IO> {
    io: IO,
    entered: bool,
    timeout: Duration,
}

impl<IO> PassthroughSession<IO> {
    /// Wrap a byte stream. The default timeout is 500 ms and is passed to
    /// transports that support configurable timeouts (serial, UDP).
    pub fn new(io: IO) -> Self {
        Self {
            io,
            entered: false,
            timeout: Duration::from_millis(500),
        }
    }

    /// Wrap a stream with an explicit timeout hint.
    pub fn with_timeout(io: IO, timeout: Duration) -> Self {
        Self {
            io,
            entered: false,
            timeout,
        }
    }

    /// Borrow the underlying stream.
    pub fn io(&self) -> &IO {
        &self.io
    }

    /// Mutably borrow the underlying stream.
    pub fn io_mut(&mut self) -> &mut IO {
        &mut self.io
    }

    /// Consume the session and return the stream.
    pub fn into_inner(self) -> IO {
        self.io
    }

    /// Configured timeout hint for the transport.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Update the timeout hint (serial/UDP streams apply it on their next I/O).
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Whether a successful `OP_ENTER` was observed on this stream.
    pub const fn is_entered(&self) -> bool {
        self.entered
    }
}

impl<IO: Read + Write> PassthroughSession<IO> {
    fn exchange(
        &mut self,
        opcode: u8,
        bus: u8,
        node: u8,
        hi: u8,
        lo: u8,
        payload: &[u8],
    ) -> Result<(StatusCode, Vec<u8>), SessionError> {
        let frame = Frame {
            version: crate::codec::PROTOCOL_VERSION,
            opcode,
            bus,
            node,
            hi,
            lo,
            payload,
        };
        let mut tx = [0u8; MAX_FRAME_LEN];
        let len = encode_frame(&frame, &mut tx)?;
        self.io.write_all(&tx[..len])?;
        // A datagram transport flushes implicitly; serial CDC users may still
        // need this. Ignore a flush error here: the response read is authoritative.
        let _ = self.io.flush();

        let expected = response_opcode(opcode);
        let mut last_unexpected = 0u8;
        for _ in 0..=MAX_STALE_FRAMES {
            let response = self.read_frame()?;
            if response.status() == StatusCode::SessionExpired {
                if response.opcode == expected {
                    // The reply to *this* request reports expiry.
                    self.entered = false;
                    return Err(SessionError::Status(StatusCode::SessionExpired));
                }
                // Unsolicited RESP_EXIT from a previous session epoch: the
                // watchdog fired while no host was reading, so the frame
                // sat queued until now. The bridge answers requests in
                // order, so the true reply to the request just sent
                // follows this frame — discard the stale expiry and keep
                // draining (a mid-operation expiry surfaces as the real
                // reply carrying NotInPassthrough/SessionExpired instead).
                last_unexpected = response.opcode;
                continue;
            }
            if response.opcode != expected {
                last_unexpected = response.opcode;
                continue; // discard stale/delayed frame and keep draining
            }
            let status = response.status();
            if status == StatusCode::Ok {
                return Ok((status, response.payload));
            }
            if status == StatusCode::NotInPassthrough {
                self.entered = false;
            }
            return Err(SessionError::Status(status));
        }
        Err(SessionError::UnexpectedOpcode(last_unexpected))
    }

    /// Read one complete frame, resynchronising on `0xA5` and skipping noise.
    ///
    /// Empty reads (`Ok(0)` / `WouldBlock`) are retried until the session
    /// deadline instead of failing immediately: serial transports may
    /// report "no data yet" long before their configured port timeout, and
    /// device replies can legitimately take seconds (e.g. a downstream
    /// firmware busy in a sensor scan while the bridge transaction waits).
    fn read_frame(&mut self) -> Result<OwnedFrame, SessionError> {
        let deadline = std::time::Instant::now() + self.timeout;
        let mut rx = [0u8; MAX_FRAME_LEN];
        for _ in 0..MAX_RESYNC_BYTES {
            // Find the next sync byte, one byte at a time. A partial or
            // corrupted frame therefore cannot wedge the session.
            let mut sync = [0u8; 1];
            self.read_until(&mut sync, deadline)?;
            if sync[0] != PT_SYNC {
                continue;
            }
            rx[0] = PT_SYNC;
            self.read_exact_until(&mut rx[1..PT_HEADER_LEN], deadline)?;
            let payload_len = u16::from_le_bytes([rx[7], rx[8]]) as usize;
            if payload_len > PT_MAX_PAYLOAD {
                continue;
            }
            let total = PT_OVERHEAD + payload_len;
            self.read_exact_until(&mut rx[PT_HEADER_LEN..total], deadline)?;
            match decode_frame(&rx[..total]) {
                Ok(frame) => {
                    return Ok(OwnedFrame {
                        opcode: frame.opcode,
                        bus: frame.bus,
                        node: frame.node,
                        hi: frame.hi,
                        lo: frame.lo,
                        payload: frame.payload.to_vec(),
                    });
                }
                Err(FrameError::InvalidCrc | FrameError::UnsupportedVersion(_)) => continue,
                Err(error) => return Err(SessionError::Codec(error)),
            }
        }
        Err(SessionError::Timeout)
    }

    fn read_exact_until(
        &mut self,
        buf: &mut [u8],
        deadline: std::time::Instant,
    ) -> Result<(), SessionError> {
        let mut pos = 0;
        while pos < buf.len() {
            pos += self.read_until(&mut buf[pos..], deadline)?;
        }
        Ok(())
    }

    /// Read once, tolerating empty polls until `deadline`.
    ///
    /// Returns the number of bytes yielded by the first non-empty read.
    /// Blocking streams simply return from their own read; nonblocking
    /// streams (and serial ports whose termios timeout reports `Ok(0)`)
    /// are polled with a short sleep so a delayed reply is waited out
    /// properly instead of failing on the first empty read.
    fn read_until(
        &mut self,
        buf: &mut [u8],
        deadline: std::time::Instant,
    ) -> Result<usize, SessionError> {
        loop {
            match self.io.read(buf) {
                Ok(0) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(SessionError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(n) => return Ok(n),
                Err(error)
                    if error.kind() == std::io::ErrorKind::Interrupted
                        || error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if std::time::Instant::now() >= deadline {
                        return Err(SessionError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => return Err(SessionError::Io(error)),
            }
        }
    }

    fn ensure_entered(&self) -> Result<(), SessionError> {
        if self.entered {
            Ok(())
        } else {
            Err(SessionError::NotEntered)
        }
    }

    /// Enter passthrough mode. The device refuses while any node is armed.
    pub fn enter(&mut self) -> Result<(), SessionError> {
        let (status, _) = self.exchange(OP_ENTER, BUS_BROADCAST_ALL, NODE_ALL, 0, 0, &[])?;
        if status != StatusCode::Ok {
            return Err(SessionError::Status(status));
        }
        self.entered = true;
        Ok(())
    }

    /// Leave passthrough mode; the device disarms every bus on exit.
    pub fn exit(&mut self) -> Result<(), SessionError> {
        let result = self.exchange(OP_EXIT, BUS_BROADCAST_ALL, NODE_ALL, 0, 0, &[]);
        self.entered = false;
        result.map(|_| ())
    }

    /// Refresh the device watchdog without a bus transaction.
    pub fn keepalive(&mut self) -> Result<(), SessionError> {
        self.exchange(OP_KEEPALIVE, BUS_I2C_BASE, 0, 0, 0, &[])?;
        Ok(())
    }

    /// Ping `node` on I2C bus 0.
    pub fn ping(&mut self, node: u8) -> Result<(), SessionError> {
        self.exchange(OP_PING, BUS_I2C_BASE, node, 0, 0, &[])?;
        Ok(())
    }

    /// Negotiate protocol version and bus capabilities (header only).
    pub fn get_info(&mut self) -> Result<DeviceInfo, SessionError> {
        let (_, payload) = self.exchange(OP_GET_INFO, BUS_I2C_BASE, 0, 0, 0, &[])?;
        DeviceInfo::decode(&payload[..payload.len().min(DEVICE_INFO_LEN)])
            .map_err(SessionError::Codec)
    }

    /// Query the full `OP_GET_INFO` manifest including all [`BusDescriptor`] entries.
    pub fn get_manifest(&mut self) -> Result<(DeviceInfo, Vec<BusDescriptor>), SessionError> {
        let (_, payload) = self.exchange(OP_GET_INFO, BUS_I2C_BASE, 0, 0, 0, &[])?;
        let mut descs = [BusDescriptor {
            bus_id: 0,
            mode: BusMode::I2c,
            default_baud: 0,
            flags: 0,
        }; MAX_BUS_DESCRIPTORS];
        let (info, count) =
            decode_device_manifest(&payload, &mut descs).map_err(SessionError::Codec)?;
        Ok((info, descs[..count].to_vec()))
    }

    /// Send an `OP_DISCOVER` probe over this session and decode the manifest.
    pub fn discover(&mut self) -> Result<(DeviceInfo, Vec<BusDescriptor>), SessionError> {
        let (_, payload) = self.exchange(OP_DISCOVER, BUS_I2C_BASE, 0, 0, 0, &[])?;
        let mut descs = [BusDescriptor {
            bus_id: 0,
            mode: BusMode::I2c,
            default_baud: 0,
            flags: 0,
        }; MAX_BUS_DESCRIPTORS];
        let (info, count) =
            decode_device_manifest(&payload, &mut descs).map_err(SessionError::Codec)?;
        Ok((info, descs[..count].to_vec()))
    }

    /// Configure downstream `bus` baud rate and timeout in a single frame (`OP_SET_BUS_CONFIG`).
    pub fn configure_bus(
        &mut self,
        bus: u8,
        baud: u32,
        timeout_ms: u16,
    ) -> Result<(), SessionError> {
        self.ensure_entered()?;
        let mut payload = [0u8; 6];
        payload[0..4].copy_from_slice(&baud.to_le_bytes());
        payload[4..6].copy_from_slice(&timeout_ms.to_le_bytes());
        self.exchange(OP_SET_BUS_CONFIG, bus, 0, 0, 0, &payload)?;
        Ok(())
    }

    /// Begin a host board OTA self-update (`OP_OTA_BEGIN`).
    pub fn ota_begin(
        &mut self,
        total_size: u32,
        crc32: u32,
        target_slot: u8,
    ) -> Result<(), SessionError> {
        let mut payload = [0u8; 9];
        payload[0..4].copy_from_slice(&total_size.to_le_bytes());
        payload[4..8].copy_from_slice(&crc32.to_le_bytes());
        payload[8] = target_slot;
        self.exchange(OP_OTA_BEGIN, BUS_BROADCAST_ALL, NODE_ALL, 0, 0, &payload)?;
        Ok(())
    }

    /// Write an idempotent host board OTA chunk (`OP_OTA_WRITE`).
    pub fn ota_write(&mut self, offset: u32, chunk: &[u8]) -> Result<(), SessionError> {
        if 4 + chunk.len() > PT_MAX_PAYLOAD {
            return Err(SessionError::Codec(FrameError::PayloadTooLarge));
        }
        let mut payload = Vec::with_capacity(4 + chunk.len());
        payload.extend_from_slice(&offset.to_le_bytes());
        payload.extend_from_slice(chunk);
        self.exchange(OP_OTA_WRITE, BUS_BROADCAST_ALL, NODE_ALL, 0, 0, &payload)?;
        Ok(())
    }

    /// Verify staged host board OTA image CRC32 and mark inactive slot bootable (`OP_OTA_COMMIT`).
    pub fn ota_commit(&mut self, crc32: u32) -> Result<(), SessionError> {
        self.exchange(
            OP_OTA_COMMIT,
            BUS_BROADCAST_ALL,
            NODE_ALL,
            0,
            0,
            &crc32.to_le_bytes(),
        )?;
        Ok(())
    }

    /// Reboot host board into the newly committed OTA image (`OP_OTA_REBOOT`).
    pub fn ota_reboot(&mut self) -> Result<(), SessionError> {
        self.exchange(OP_OTA_REBOOT, BUS_BROADCAST_ALL, NODE_ALL, 0, 0, &[])?;
        Ok(())
    }

    /// Read registers from `node` on `bus`, returning the byte count received.
    pub fn read_regs(
        &mut self,
        bus: u8,
        node: u8,
        reg: u16,
        out: &mut [u8],
    ) -> Result<usize, SessionError> {
        self.ensure_entered()?;
        let len = out.len().min(PT_MAX_PAYLOAD);
        let request = vec![0u8; len];
        let (_, payload) = self.exchange(
            OP_READ,
            bus,
            node,
            (reg >> 8) as u8,
            reg as u8,
            &request,
        )?;
        let n = payload.len().min(out.len());
        out[..n].copy_from_slice(&payload[..n]);
        Ok(n)
    }

    /// Write registers to `node` on `bus`.
    pub fn write_regs(
        &mut self,
        bus: u8,
        node: u8,
        reg: u16,
        bytes: &[u8],
    ) -> Result<(), SessionError> {
        self.ensure_entered()?;
        self.exchange(
            OP_WRITE,
            bus,
            node,
            (reg >> 8) as u8,
            reg as u8,
            bytes,
        )?;
        Ok(())
    }

    /// Write raw downstream bytes (no register prefix), e.g. a one-byte
    /// `I2C_CMD_ENTER_BOOTLOADER` strobe or a Katapult frame.
    pub fn raw_write(&mut self, bus: u8, node: u8, payload: &[u8]) -> Result<(), SessionError> {
        self.ensure_entered()?;
        let frame = Frame::raw_write(bus, node, payload);
        self.exchange(frame.opcode, bus, node, frame.hi, frame.lo, payload)?;
        Ok(())
    }

    /// Read up to `len` raw bytes from `node` on `bus`; returns the byte count
    /// actually received. `out` must have room for `len` bytes.
    pub fn raw_read(
        &mut self,
        bus: u8,
        node: u8,
        len: u16,
        out: &mut [u8],
    ) -> Result<usize, SessionError> {
        self.ensure_entered()?;
        if (len as usize) > out.len() {
            return Err(SessionError::Codec(FrameError::BufferTooSmall));
        }
        let frame = Frame::raw_read(bus, node, len);
        let (_, payload) =
            self.exchange(frame.opcode, bus, node, frame.hi, frame.lo, frame.payload)?;
        let n = payload.len().min(out.len());
        out[..n].copy_from_slice(&payload[..n]);
        Ok(n)
    }

    /// Scan a bus for responding I2C addresses.
    pub fn scan_bus(&mut self, bus: u8) -> Result<ScanMask, SessionError> {
        self.ensure_entered()?;
        let (_, payload) = self.exchange(OP_SCAN_BUS, bus, 0, 0, 0, &[])?;
        ScanMask::decode(&payload[..payload.len().min(SCAN_MASK_LEN)]).map_err(SessionError::Codec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{OP_RAW_READ, OP_RAW_WRITE};
    use std::collections::VecDeque;
    use std::vec;

    /// Loopback stream: answers each encoded request with a synthetic reply.
    /// Noise and stale frames can be injected ahead of time.
    struct Loopback {
        pending: VecDeque<Vec<u8>>,
        sent: Vec<u8>,
        raw_read_value: u8,
    }

    impl Loopback {
        fn new() -> Self {
            Self {
                pending: VecDeque::new(),
                sent: Vec::new(),
                raw_read_value: 0x5A,
            }
        }

        fn inject(&mut self, bytes: &[u8]) {
            self.pending.push_back(bytes.to_vec());
        }
    }

    impl Read for Loopback {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some(front) = self.pending.front_mut() else {
                return Ok(0);
            };
            let n = buf.len().min(front.len());
            buf[..n].copy_from_slice(&front[..n]);
            let remaining = front.split_off(n);
            *front = remaining;
            if self.pending.front().is_some_and(|f| f.is_empty()) {
                self.pending.pop_front();
            }
            Ok(n)
        }
    }

    impl Write for Loopback {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.sent.extend_from_slice(buf);
            // Decode exactly one request from the bytes just written.
            let mut bytes = [0u8; MAX_FRAME_LEN];
            let len = encode_frame(
                &decode_frame(&self.sent[self.sent.len() - buf.len()..]).unwrap(),
                &mut bytes,
            )
            .unwrap();
            let request = decode_frame(&bytes[..len]).unwrap();
            let (opcode, status, payload): (u8, StatusCode, Vec<u8>) = match request.opcode {
                OP_ENTER | OP_EXIT | OP_KEEPALIVE | OP_PING | OP_RAW_WRITE | OP_WRITE => {
                    (request.opcode, StatusCode::Ok, vec![])
                }
                OP_GET_INFO | OP_DISCOVER => {
                    let info = DeviceInfo {
                        protocol_version: crate::codec::PROTOCOL_VERSION,
                        supported_buses: crate::codec::BUS_CAP_I2C,
                        max_payload: PT_MAX_PAYLOAD as u16,
                        firmware_version: 7,
                        ota_max_chunk: 480,
                        bus_count: 0,
                    };
                    let mut payload = [0u8; DEVICE_INFO_LEN];
                    info.encode(&mut payload).unwrap();
                    (request.opcode, StatusCode::Ok, payload.to_vec())
                }
                OP_READ => (
                    request.opcode,
                    StatusCode::Ok,
                    vec![0x11; request.payload.len()],
                ),
                OP_RAW_READ => (
                    request.opcode,
                    StatusCode::Ok,
                    vec![self.raw_read_value; request.read_len() as usize],
                ),
                OP_SCAN_BUS => (request.opcode, StatusCode::Ok, vec![0x80; SCAN_MASK_LEN]),
                _ => (request.opcode, StatusCode::UnsupportedOpcode, vec![]),
            };
            let mut reply = [0u8; MAX_FRAME_LEN];
            let reply_len = encode_frame(
                &Frame::response(opcode, request.bus, request.node, status, 0, &payload),
                &mut reply,
            )
            .unwrap();
            self.pending.push_back(reply[..reply_len].to_vec());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn session() -> PassthroughSession<Loopback> {
        PassthroughSession::new(Loopback::new())
    }

    #[test]
    fn enter_ping_and_exit_round_trip() {
        let mut session = session();
        assert!(!session.is_entered());
        session.enter().unwrap();
        assert!(session.is_entered());
        session.ping(0x20).unwrap();
        session.keepalive().unwrap();
        session.exit().unwrap();
        assert!(!session.is_entered());
    }

    #[test]
    fn raw_and_register_helpers_round_trip() {
        let mut session = session();
        session.enter().unwrap();
        session.raw_write(0, 0x20, &[0xFF]).unwrap();
        let mut out = [0u8; 16];
        let n = session.raw_read(0, 0x20, 8, &mut out).unwrap();
        assert_eq!(n, 8);
        assert_eq!(&out[..n], &[0x5A; 8]);

        let mut regs = [0u8; 4];
        assert_eq!(session.read_regs(0, 0x20, 0x144, &mut regs).unwrap(), 4);
        assert_eq!(regs, [0x11; 4]);
        session.write_regs(0, 0x20, 0x130, &[1, 2]).unwrap();
        let mask = session.scan_bus(0).unwrap();
        assert_eq!(mask.bytes, [0x80; SCAN_MASK_LEN]);
        let info = session.get_info().unwrap();
        assert_eq!(info.firmware_version, 7);
    }

    #[test]
    fn stale_frames_and_noise_are_drained_before_the_reply() {
        let mut session = session();
        {
            let io = session.io_mut();
            let mut stale = [0u8; MAX_FRAME_LEN];
            let len = encode_frame(
                &Frame::response(OP_KEEPALIVE, 0, 0, StatusCode::Ok, 0, &[]),
                &mut stale,
            )
            .unwrap();
            io.inject(&stale[..len]); // valid frame for the wrong request
            io.inject(&[0x00, 0x11]); // noise before the real reply
        }
        session.ping(0x20).unwrap();
    }

    #[test]
    fn session_expired_reply_clears_entered_flag() {
        let mut session = session();
        session.enter().unwrap();
        {
            // Reply to the keepalive itself carrying SessionExpired:
            // the loopback auto-reply is queued after this injection, so
            // consume it via a raw exchange first and assert on the
            // injected-frame path through `exchange` opcode matching by
            // injecting a matching-opcode expiry instead.
            let mut expired = [0u8; MAX_FRAME_LEN];
            let len = encode_frame(
                &Frame::response(OP_KEEPALIVE, 0, 0, StatusCode::SessionExpired, 0, &[]),
                &mut expired,
            )
            .unwrap();
            session.io_mut().inject(&expired[..len]);
        }
        assert!(matches!(
            session.keepalive(),
            Err(SessionError::Status(StatusCode::SessionExpired))
        ));
        assert!(!session.is_entered());
        assert!(matches!(
            session.raw_write(0, 0x20, &[1]),
            Err(SessionError::NotEntered)
        ));
    }

    #[test]
    fn stale_expiry_frame_from_previous_epoch_is_drained() {
        let mut session = session();
        {
            // Unsolicited RESP_EXIT/SessionExpired queued before any
            // request (watchdog fired while no host was reading), then
            // the loopback's normal keepalive reply follows it.
            let mut expired = [0u8; MAX_FRAME_LEN];
            let len = encode_frame(
                &Frame::response(OP_EXIT, 0, 0, StatusCode::SessionExpired, 0, &[]),
                &mut expired,
            )
            .unwrap();
            session.io_mut().inject(&expired[..len]);
        }
        session.enter().unwrap();
        assert!(session.is_entered());
        session.keepalive().unwrap();
    }

    #[test]
    fn raw_read_rejects_undersized_output() {
        let mut session = session();
        session.enter().unwrap();
        assert!(matches!(
            session.raw_read(0, 0x20, 8, &mut [0u8; 4]),
            Err(SessionError::Codec(FrameError::BufferTooSmall))
        ));
    }
}
