//! Symmetric passthrough wire codec (protocol v2).
//!
//! Shared verbatim by the device server and every host transport. Protocol v2
//! widens the payload length field to a 2-byte little-endian `u16` (supporting
//! up to [`PT_MAX_PAYLOAD`] = 512 bytes), returns explicit [`BusDescriptor`]
//! manifests in [`OP_GET_INFO`] / [`OP_DISCOVER`], and adds
//! [`OP_SET_BUS_CONFIG`] and host OTA self-update opcodes (`0x40..=0x43`).

/// Synchronization byte of every passthrough frame.
pub const PT_SYNC: u8 = 0xA5;
/// Current passthrough protocol version (v2).
pub const PROTOCOL_VERSION: u8 = 0x02;
/// Number of header bytes before the payload (`sync, ver, op, bus, node, hi, lo, len_lo, len_hi`).
pub const PT_HEADER_LEN: usize = 9;
/// Number of trailing CRC bytes.
pub const PT_CRC_LEN: usize = 2;
/// Fixed framing overhead (header + CRC).
pub const PT_OVERHEAD: usize = PT_HEADER_LEN + PT_CRC_LEN;
/// Maximum payload carried by one passthrough frame.
pub const PT_MAX_PAYLOAD: usize = 512;
/// Largest complete passthrough frame (`9 + 512 + 2`).
pub const MAX_FRAME_LEN: usize = PT_HEADER_LEN + PT_MAX_PAYLOAD + PT_CRC_LEN;
/// Mask applied to a request opcode to obtain its response opcode.
pub const RESPONSE_FLAG: u8 = 0x80;

/// Request opcode: link/status ping (no bus transaction).
pub const OP_PING: u8 = 0x01;
/// Request opcode: enter safety-gated passthrough mode.
pub const OP_ENTER: u8 = 0x02;
/// Request opcode: exit passthrough mode and disarm all buses.
pub const OP_EXIT: u8 = 0x03;
/// Request opcode: capability / version / bus manifest query.
pub const OP_GET_INFO: u8 = 0x04;
/// Request opcode: UDP auto-discovery probe (returns the `OP_GET_INFO` manifest).
pub const OP_DISCOVER: u8 = 0x05;
/// Request opcode: register read on the selected bus.
pub const OP_READ: u8 = 0x10;
/// Request opcode: register write on the selected bus.
pub const OP_WRITE: u8 = 0x11;
/// Request opcode: atomic raw packet dispatch (`send_packet`).
pub const OP_SYNC_WRITE: u8 = 0x12;
/// Request opcode: raw downstream write, no register prefix.
pub const OP_RAW_WRITE: u8 = 0x13;
/// Request opcode: raw downstream read; `[hi, lo]` is big-endian length.
pub const OP_RAW_READ: u8 = 0x14;
/// Request opcode: configure downstream `frame.bus` (`[baud: u32 LE][timeout_ms: u16 LE]`).
pub const OP_SET_BUS_CONFIG: u8 = 0x15;
/// Request opcode: single-frame I2C address discovery.
pub const OP_SCAN_BUS: u8 = 0x20;
/// Request opcode: refresh the device watchdog without a bus transaction.
pub const OP_KEEPALIVE: u8 = 0x30;
/// Request opcode: emergency disarm; leaves passthrough mode.
pub const OP_EMERGENCY_STOP: u8 = 0x31;
/// Request opcode: begin host board OTA self-update (`[total_size: u32 LE][crc32: u32 LE][target_slot: u8]`).
pub const OP_OTA_BEGIN: u8 = 0x40;
/// Request opcode: write an idempotent host OTA chunk (`[offset: u32 LE][chunk..]`).
pub const OP_OTA_WRITE: u8 = 0x41;
/// Request opcode: verify full host OTA image CRC32 and mark inactive slot bootable (`[crc32: u32 LE]`).
pub const OP_OTA_COMMIT: u8 = 0x42;
/// Request opcode: reboot host board into the newly committed OTA image.
pub const OP_OTA_REBOOT: u8 = 0x43;

/// Response opcode: ping.
pub const RESP_PING: u8 = OP_PING | RESPONSE_FLAG;
/// Response opcode: enter.
pub const RESP_ENTER: u8 = OP_ENTER | RESPONSE_FLAG;
/// Response opcode: exit (also used for watchdog expiry).
pub const RESP_EXIT: u8 = OP_EXIT | RESPONSE_FLAG;
/// Response opcode: capability / bus manifest response.
pub const RESP_GET_INFO: u8 = OP_GET_INFO | RESPONSE_FLAG;
/// Response opcode: UDP auto-discovery response.
pub const RESP_DISCOVER: u8 = OP_DISCOVER | RESPONSE_FLAG;
/// Response opcode: register read reply.
pub const RESP_READ: u8 = OP_READ | RESPONSE_FLAG;
/// Response opcode: register write ACK.
pub const RESP_WRITE: u8 = OP_WRITE | RESPONSE_FLAG;
/// Response opcode: raw packet ACK.
pub const RESP_SYNC_WRITE: u8 = OP_SYNC_WRITE | RESPONSE_FLAG;
/// Response opcode: raw downstream write ACK.
pub const RESP_RAW_WRITE: u8 = OP_RAW_WRITE | RESPONSE_FLAG;
/// Response opcode: raw downstream read reply.
pub const RESP_RAW_READ: u8 = OP_RAW_READ | RESPONSE_FLAG;
/// Response opcode: downstream bus configuration ACK.
pub const RESP_SET_BUS_CONFIG: u8 = OP_SET_BUS_CONFIG | RESPONSE_FLAG;
/// Response opcode: I2C address bitmask.
pub const RESP_SCAN_BUS: u8 = OP_SCAN_BUS | RESPONSE_FLAG;
/// Response opcode: keepalive ACK.
pub const RESP_KEEPALIVE: u8 = OP_KEEPALIVE | RESPONSE_FLAG;
/// Response opcode: emergency-stop ACK.
pub const RESP_EMERGENCY_STOP: u8 = OP_EMERGENCY_STOP | RESPONSE_FLAG;
/// Response opcode: host OTA begin ACK.
pub const RESP_OTA_BEGIN: u8 = OP_OTA_BEGIN | RESPONSE_FLAG;
/// Response opcode: host OTA write ACK.
pub const RESP_OTA_WRITE: u8 = OP_OTA_WRITE | RESPONSE_FLAG;
/// Response opcode: host OTA commit ACK.
pub const RESP_OTA_COMMIT: u8 = OP_OTA_COMMIT | RESPONSE_FLAG;
/// Response opcode: host OTA reboot ACK.
pub const RESP_OTA_REBOOT: u8 = OP_OTA_REBOOT | RESPONSE_FLAG;

/// First I2C bus ID (`I2C0`).
pub const BUS_I2C_BASE: u8 = 0x00;
/// Last I2C bus ID (`I2C15`).
pub const BUS_I2C_LAST: u8 = 0x0F;
/// First UART bus ID (`UART0`).
pub const BUS_UART_BASE: u8 = 0x10;
/// Last UART bus ID (`UART15`).
pub const BUS_UART_LAST: u8 = 0x1F;
/// First CAN bus ID (`CAN0`); reserved in protocol v1.
pub const BUS_CAN_BASE: u8 = 0x20;
/// Last CAN bus ID (`CAN15`); reserved in protocol v1.
pub const BUS_CAN_LAST: u8 = 0x2F;
/// Local flight-controller control-table bus ID.
pub const BUS_LOCAL: u8 = 0xF0;
/// Broadcast-to-all-buses ID (used for disarm and mode entry verification).
pub const BUS_BROADCAST_ALL: u8 = 0xFF;

/// Capability bit for I2C buses in [`DeviceInfo::supported_buses`].
pub const BUS_CAP_I2C: u32 = 1 << 0;
/// Capability bit for UART buses in [`DeviceInfo::supported_buses`].
pub const BUS_CAP_UART: u32 = 1 << 1;
/// Capability bit for CAN buses in [`DeviceInfo::supported_buses`].
pub const BUS_CAP_CAN: u32 = 1 << 2;
/// Capability bit for the local flight-controller bus.
pub const BUS_CAP_LOCAL: u32 = 1 << 3;
/// Capability bit indicating support for host board OTA self-update (`OP_OTA_*`).
pub const BUS_CAP_HOST_OTA: u32 = 1 << 4;

/// Local FC register: passthrough mode state (`u8`: `0` normal, `1` active).
pub const LOCAL_REG_MODE_STATE: u16 = 0x00;
/// Local FC register: firmware version (`u32`).
pub const LOCAL_REG_FIRMWARE_VERSION: u16 = 0x02;
/// Local FC register: capability bitmask (`u32`).
pub const LOCAL_REG_CAPABILITIES: u16 = 0x08;
/// Local FC register: error flags (`u32`).
pub const LOCAL_REG_ERROR_FLAGS: u16 = 0x0C;
/// Local FC register: thermal telemetry, degrees Celsius (`f32`).
pub const LOCAL_REG_TEMPERATURE: u16 = 0x10;
/// Local FC register: passthrough watchdog timeout mirror, milliseconds (`u16`).
pub const LOCAL_REG_WATCHDOG_TIMEOUT_MS: u16 = 0x14;

/// Number of bytes in an encoded [`DeviceInfo`] header.
pub const DEVICE_INFO_LEN: usize = 14;
/// Number of bytes in one encoded [`BusDescriptor`].
pub const BUS_DESCRIPTOR_LEN: usize = 8;
/// Maximum number of [`BusDescriptor`] entries carried in one manifest packet.
pub const MAX_BUS_DESCRIPTORS: usize = 16;
/// Number of bytes in a 128-address I2C scan bitmask.
pub const SCAN_MASK_LEN: usize = 16;
/// Default passthrough watchdog timeout in milliseconds.
pub const DEFAULT_WATCHDOG_MS: u16 = 500;

/// Electrical / framing mode reported for a downstream bus slot in a
/// [`BusDescriptor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BusMode {
    /// I2C controller (`0x00..=0x0F`).
    I2c = 0,
    /// Full-duplex TTL UART (`0x10..=0x1F`).
    UartFullDuplex = 1,
    /// Half-duplex RS-485 transceiver with DE/RE direction control.
    Rs485 = 2,
    /// Dual-pin (`TX` + `RX` externally tied) single-wire UART with TX-echo discard.
    UartSingleWire = 3,
    /// CAN / FDCAN bus (`0x20..=0x2F`).
    Can = 4,
}

impl BusMode {
    /// Convert a wire byte into a [`BusMode`]; unknown values (including `0xFF`) return `None`.
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::I2c),
            1 => Some(Self::UartFullDuplex),
            2 => Some(Self::Rs485),
            3 => Some(Self::UartSingleWire),
            4 => Some(Self::Can),
            _ => None,
        }
    }

    /// Wire byte representation of this bus mode.
    pub const fn as_byte(self) -> u8 {
        self as u8
    }
}

/// Typed status code carried in `hi` of a response frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StatusCode {
    /// Transaction succeeded.
    Ok = 0x00,
    /// A downstream node (or the FC) reported torque enabled at mode entry.
    NotDisarmed = 0x01,
    /// Command received while passthrough mode is inactive.
    NotInPassthrough = 0x02,
    /// The bus ID is not routed by the device.
    InvalidBus = 0x03,
    /// Downstream bus did not acknowledge.
    BusNak = 0x04,
    /// Downstream bus transaction timed out.
    BusTimeout = 0x05,
    /// Downstream bus is owned by another task.
    BusBusy = 0x06,
    /// Payload length is zero or exceeds the frame MTU.
    InvalidLength = 0x07,
    /// Frame CRC-16 did not match.
    InvalidCrc = 0x08,
    /// Opcode is unknown or not permitted.
    UnsupportedOpcode = 0x09,
    /// Frame version is not [`PROTOCOL_VERSION`].
    UnsupportedVersion = 0x0A,
    /// Device-side execution or safety fault.
    ExecutionFault = 0x0B,
    /// Passthrough session timed out and was safely exited (v1.1).
    SessionExpired = 0x0C,
}

impl StatusCode {
    /// Convert a wire byte into a status code; unknown values map to
    /// [`StatusCode::ExecutionFault`].
    pub const fn from_byte(byte: u8) -> Self {
        match byte {
            0x00 => Self::Ok,
            0x01 => Self::NotDisarmed,
            0x02 => Self::NotInPassthrough,
            0x03 => Self::InvalidBus,
            0x04 => Self::BusNak,
            0x05 => Self::BusTimeout,
            0x06 => Self::BusBusy,
            0x07 => Self::InvalidLength,
            0x08 => Self::InvalidCrc,
            0x09 => Self::UnsupportedOpcode,
            0x0A => Self::UnsupportedVersion,
            0x0C => Self::SessionExpired,
            _ => Self::ExecutionFault,
        }
    }

    /// Wire byte of this status code.
    pub const fn as_byte(self) -> u8 {
        self as u8
    }

    /// Human-readable description of this status code.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Ok => "passthrough ok",
            Self::NotDisarmed => "passthrough entry refused: not disarmed",
            Self::NotInPassthrough => "passthrough mode is not active",
            Self::InvalidBus => "passthrough bus is not routed",
            Self::BusNak => "passthrough downstream bus no-acknowledge",
            Self::BusTimeout => "passthrough downstream bus timeout",
            Self::BusBusy => "passthrough downstream bus busy",
            Self::InvalidLength => "passthrough invalid payload length",
            Self::InvalidCrc => "passthrough frame CRC mismatch",
            Self::UnsupportedOpcode => "passthrough unsupported opcode",
            Self::UnsupportedVersion => "passthrough unsupported protocol version",
            Self::ExecutionFault => "passthrough execution fault",
            Self::SessionExpired => "passthrough session expired",
        }
    }
}

impl core::fmt::Display for StatusCode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.description())
    }
}

/// Partitioned bus identifier classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusKind {
    /// I2C bus `0x00..=0x0F`.
    I2c,
    /// UART bus `0x10..=0x1F` (framed register protocol only).
    Uart,
    /// CAN bus `0x20..=0x2F` (reserved in v1).
    Can,
    /// Local flight-controller control table (`0xF0`).
    Local,
    /// All buses (`0xFF`).
    BroadcastAll,
    /// Unassigned / reserved bus ID.
    Invalid,
}

/// Classify a raw bus ID.
pub const fn bus_kind(bus: u8) -> BusKind {
    match bus {
        BUS_I2C_BASE..=BUS_I2C_LAST => BusKind::I2c,
        BUS_UART_BASE..=BUS_UART_LAST => BusKind::Uart,
        BUS_CAN_BASE..=BUS_CAN_LAST => BusKind::Can,
        BUS_LOCAL => BusKind::Local,
        BUS_BROADCAST_ALL => BusKind::BroadcastAll,
        _ => BusKind::Invalid,
    }
}

/// Obtain the response opcode for a request opcode (set the MSB).
pub const fn response_opcode(opcode: u8) -> u8 {
    opcode | RESPONSE_FLAG
}

/// Decoded passthrough frame borrowed from the input buffer.
///
/// Both request and response frames share this layout. Use [`Frame::register`]
/// for register requests, [`Frame::read_len`] for `OP_RAW_READ`, and
/// [`Frame::status`] / [`Frame::flags`] for responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame<'a> {
    /// Protocol version byte.
    pub version: u8,
    /// Request or response opcode.
    pub opcode: u8,
    /// Partitioned bus ID.
    pub bus: u8,
    /// Target node address on that bus.
    pub node: u8,
    /// Request: register high byte / raw-read length high byte; response: status.
    pub hi: u8,
    /// Request: register low byte / raw-read length low byte; response: flags.
    pub lo: u8,
    /// Frame payload.
    pub payload: &'a [u8],
}

impl<'a> Frame<'a> {
    /// Build a register request frame with a 16-bit register pointer.
    pub const fn request(
        opcode: u8,
        bus: u8,
        node: u8,
        reg: u16,
        payload: &'a [u8],
    ) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            opcode,
            bus,
            node,
            hi: (reg >> 8) as u8,
            lo: reg as u8,
            payload,
        }
    }

    /// Build a response frame carrying a typed status code.
    pub const fn response(
        request_opcode: u8,
        bus: u8,
        node: u8,
        status: StatusCode,
        flags: u8,
        payload: &'a [u8],
    ) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            opcode: response_opcode(request_opcode),
            bus,
            node,
            hi: status.as_byte(),
            lo: flags,
            payload,
        }
    }

    /// Build a raw write request (no register prefix; `[hi, lo] = 0`).
    pub const fn raw_write(bus: u8, node: u8, payload: &'a [u8]) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            opcode: OP_RAW_WRITE,
            bus,
            node,
            hi: 0,
            lo: 0,
            payload,
        }
    }

    /// Build a raw read request with a big-endian 16-bit length in `[hi, lo]`.
    pub const fn raw_read(bus: u8, node: u8, read_len: u16) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            opcode: OP_RAW_READ,
            bus,
            node,
            hi: (read_len >> 8) as u8,
            lo: read_len as u8,
            payload: &[],
        }
    }

    /// Big-endian register pointer of a register request frame.
    pub const fn register(&self) -> u16 {
        ((self.hi as u16) << 8) | self.lo as u16
    }

    /// Big-endian requested byte count of an [`OP_RAW_READ`] frame.
    pub const fn read_len(&self) -> u16 {
        ((self.hi as u16) << 8) | self.lo as u16
    }

    /// Typed status carried in `hi` of a response frame.
    pub const fn status(&self) -> StatusCode {
        StatusCode::from_byte(self.hi)
    }

    /// Sub-status / reserved flags carried in `lo` of a response frame.
    pub const fn flags(&self) -> u8 {
        self.lo
    }
}

/// Errors produced by the frame codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// Fewer than [`PT_OVERHEAD`] bytes were supplied.
    ShortFrame,
    /// Sync byte was not [`PT_SYNC`].
    InvalidSync,
    /// Unsupported version byte.
    UnsupportedVersion(u8),
    /// Payload exceeds [`PT_MAX_PAYLOAD`].
    PayloadTooLarge,
    /// Declared length does not match the supplied byte count.
    LengthMismatch,
    /// Opcode-specific payload has an invalid length.
    InvalidLength,
    /// CRC-16/CCITT-FALSE did not match.
    InvalidCrc,
    /// The caller's output buffer is too small.
    BufferTooSmall,
}

impl FrameError {
    /// Map a codec error to the closest wire status code.
    pub const fn status(self) -> StatusCode {
        match self {
            Self::ShortFrame
            | Self::LengthMismatch
            | Self::InvalidLength
            | Self::BufferTooSmall
            | Self::PayloadTooLarge => StatusCode::InvalidLength,
            Self::InvalidSync | Self::InvalidCrc => StatusCode::InvalidCrc,
            Self::UnsupportedVersion(_) => StatusCode::UnsupportedVersion,
        }
    }
}

impl core::fmt::Display for FrameError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ShortFrame => f.write_str("short frame"),
            Self::InvalidSync => f.write_str("invalid sync byte"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported version: {v}"),
            Self::PayloadTooLarge => f.write_str("payload exceeds MTU"),
            Self::LengthMismatch => f.write_str("length mismatch"),
            Self::InvalidLength => f.write_str("invalid payload length"),
            Self::InvalidCrc => f.write_str("CRC mismatch"),
            Self::BufferTooSmall => f.write_str("buffer too small"),
        }
    }
}

/// CRC-16/CCITT-FALSE (poly `0x1021`, init `0xFFFF`, no reflection).
pub fn crc16_ccitt(bytes: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &byte in bytes {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// IEEE 802.3 CRC-32 (poly `0xEDB88320`, init `0xFFFFFFFF`, xor-out `0xFFFFFFFF`).
///
/// Used by host board OTA (`OP_OTA_BEGIN` / `OP_OTA_COMMIT`) to verify complete
/// firmware images end-to-end.
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Serialize a frame into `out`, returning the number of bytes written.
pub fn encode_frame(frame: &Frame<'_>, out: &mut [u8]) -> Result<usize, FrameError> {
    let len = frame.payload.len();
    if len > PT_MAX_PAYLOAD {
        return Err(FrameError::PayloadTooLarge);
    }
    let total = PT_OVERHEAD + len;
    if out.len() < total {
        return Err(FrameError::BufferTooSmall);
    }
    let len_bytes = (len as u16).to_le_bytes();
    out[0] = PT_SYNC;
    out[1] = PROTOCOL_VERSION;
    out[2] = frame.opcode;
    out[3] = frame.bus;
    out[4] = frame.node;
    out[5] = frame.hi;
    out[6] = frame.lo;
    out[7] = len_bytes[0];
    out[8] = len_bytes[1];
    out[PT_HEADER_LEN..PT_HEADER_LEN + len].copy_from_slice(frame.payload);
    let crc = crc16_ccitt(&out[..PT_HEADER_LEN + len]);
    out[PT_HEADER_LEN + len..total].copy_from_slice(&crc.to_le_bytes());
    Ok(total)
}

/// Decode and validate one complete frame from `bytes`.
pub fn decode_frame(bytes: &[u8]) -> Result<Frame<'_>, FrameError> {
    if bytes.len() < PT_OVERHEAD {
        return Err(FrameError::ShortFrame);
    }
    if bytes[0] != PT_SYNC {
        return Err(FrameError::InvalidSync);
    }
    if bytes[1] != PROTOCOL_VERSION {
        return Err(FrameError::UnsupportedVersion(bytes[1]));
    }
    let len = u16::from_le_bytes([bytes[7], bytes[8]]) as usize;
    if len > PT_MAX_PAYLOAD {
        return Err(FrameError::PayloadTooLarge);
    }
    let total = PT_OVERHEAD + len;
    if bytes.len() < total {
        return Err(FrameError::ShortFrame);
    }
    if bytes.len() != total {
        return Err(FrameError::LengthMismatch);
    }
    let expected = u16::from_le_bytes([bytes[PT_HEADER_LEN + len], bytes[PT_HEADER_LEN + len + 1]]);
    if crc16_ccitt(&bytes[..PT_HEADER_LEN + len]) != expected {
        return Err(FrameError::InvalidCrc);
    }
    Ok(Frame {
        version: bytes[1],
        opcode: bytes[2],
        bus: bytes[3],
        node: bytes[4],
        hi: bytes[5],
        lo: bytes[6],
        payload: &bytes[PT_HEADER_LEN..PT_HEADER_LEN + len],
    })
}

/// Explicit descriptor for one populated downstream bus slot (8 bytes LE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusDescriptor {
    /// Partitioned bus ID (`0x00..=0x0F` I2C, `0x10..=0x1F` UART, `0x20..=0x2F` CAN).
    pub bus_id: u8,
    /// Electrical / framing mode of this bus slot.
    pub mode: BusMode,
    /// Default baud rate or clock frequency (e.g. `400_000` Hz for I2C, `115_200` for UART).
    pub default_baud: u32,
    /// Reserved per-bus capability flags.
    pub flags: u8,
}

impl BusDescriptor {
    /// Encode this descriptor into [`BUS_DESCRIPTOR_LEN`] (8) bytes LE.
    pub fn encode(&self, out: &mut [u8]) -> Result<usize, FrameError> {
        if out.len() < BUS_DESCRIPTOR_LEN {
            return Err(FrameError::BufferTooSmall);
        }
        out[0] = self.bus_id;
        out[1] = self.mode.as_byte();
        out[2..6].copy_from_slice(&self.default_baud.to_le_bytes());
        out[6] = self.flags;
        out[7] = 0;
        Ok(BUS_DESCRIPTOR_LEN)
    }

    /// Decode a [`BusDescriptor`] from [`BUS_DESCRIPTOR_LEN`] bytes LE.
    pub fn decode(bytes: &[u8]) -> Result<Self, FrameError> {
        if bytes.len() < BUS_DESCRIPTOR_LEN {
            return Err(FrameError::ShortFrame);
        }
        let mode = BusMode::from_byte(bytes[1]).ok_or(FrameError::InvalidLength)?;
        Ok(Self {
            bus_id: bytes[0],
            mode,
            default_baud: u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]),
            flags: bytes[6],
        })
    }
}

/// Capability response header of [`OP_GET_INFO`] and [`OP_DISCOVER`].
///
/// On the wire this 14-byte header is immediately followed by `bus_count` ×
/// [`BusDescriptor`] entries (8 bytes each).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Protocol version implemented by the device.
    pub protocol_version: u8,
    /// Bitmask of routed buses and capabilities ([`BUS_CAP_I2C`], [`BUS_CAP_HOST_OTA`], ...).
    pub supported_buses: u32,
    /// Maximum payload in one frame (normally [`PT_MAX_PAYLOAD`]).
    pub max_payload: u16,
    /// Flight-controller / bridge firmware version (application-defined).
    pub firmware_version: u32,
    /// Maximum OTA chunk bytes accepted in one `OP_OTA_WRITE` frame (0 if unsupported).
    pub ota_max_chunk: u16,
    /// Number of [`BusDescriptor`] entries following this header.
    pub bus_count: u8,
}

impl DeviceInfo {
    /// Encode this header into [`DEVICE_INFO_LEN`] (14) bytes.
    pub fn encode(&self, out: &mut [u8]) -> Result<usize, FrameError> {
        if out.len() < DEVICE_INFO_LEN {
            return Err(FrameError::BufferTooSmall);
        }
        out[0] = self.protocol_version;
        out[1..5].copy_from_slice(&self.supported_buses.to_le_bytes());
        out[5..7].copy_from_slice(&self.max_payload.to_le_bytes());
        out[7..11].copy_from_slice(&self.firmware_version.to_le_bytes());
        out[11..13].copy_from_slice(&self.ota_max_chunk.to_le_bytes());
        out[13] = self.bus_count;
        Ok(DEVICE_INFO_LEN)
    }

    /// Decode a `GET_INFO` / `DISCOVER` response header.
    pub fn decode(bytes: &[u8]) -> Result<Self, FrameError> {
        if bytes.len() < DEVICE_INFO_LEN {
            return Err(FrameError::ShortFrame);
        }
        Ok(Self {
            protocol_version: bytes[0],
            supported_buses: u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]),
            max_payload: u16::from_le_bytes([bytes[5], bytes[6]]),
            firmware_version: u32::from_le_bytes([bytes[7], bytes[8], bytes[9], bytes[10]]),
            ota_max_chunk: u16::from_le_bytes([bytes[11], bytes[12]]),
            bus_count: bytes[13],
        })
    }
}

/// Encode a [`DeviceInfo`] header followed by `descriptors` into `out`.
pub fn encode_device_manifest(
    info: &DeviceInfo,
    descriptors: &[BusDescriptor],
    out: &mut [u8],
) -> Result<usize, FrameError> {
    let count = descriptors.len().min(u8::MAX as usize);
    let total = DEVICE_INFO_LEN + count * BUS_DESCRIPTOR_LEN;
    if out.len() < total || total > PT_MAX_PAYLOAD {
        return Err(FrameError::BufferTooSmall);
    }
    let header = DeviceInfo {
        bus_count: count as u8,
        ..*info
    };
    let mut pos = header.encode(out)?;
    for desc in &descriptors[..count] {
        pos += desc.encode(&mut out[pos..])?;
    }
    Ok(pos)
}

/// Decode a [`DeviceInfo`] header and up to `out_descriptors.len()` entries.
///
/// Returns `(info, decoded_descriptor_count)`.
pub fn decode_device_manifest(
    bytes: &[u8],
    out_descriptors: &mut [BusDescriptor],
) -> Result<(DeviceInfo, usize), FrameError> {
    let info = DeviceInfo::decode(bytes)?;
    let expected = DEVICE_INFO_LEN + info.bus_count as usize * BUS_DESCRIPTOR_LEN;
    if bytes.len() < expected {
        return Err(FrameError::ShortFrame);
    }
    let mut decoded = 0usize;
    let max_out = out_descriptors.len().min(info.bus_count as usize);
    for i in 0..max_out {
        let start = DEVICE_INFO_LEN + i * BUS_DESCRIPTOR_LEN;
        out_descriptors[i] = BusDescriptor::decode(&bytes[start..start + BUS_DESCRIPTOR_LEN])?;
        decoded += 1;
    }
    Ok((info, decoded))
}

/// Bitmask of 128 responding 7-bit I2C addresses (16 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanMask {
    /// Raw bitmask; bit `n` represents I2C address `n`.
    pub bytes: [u8; SCAN_MASK_LEN],
}

impl ScanMask {
    /// Empty scan mask.
    pub const fn new() -> Self {
        Self {
            bytes: [0u8; SCAN_MASK_LEN],
        }
    }

    /// Build a mask from a list of 7-bit addresses.
    pub fn from_addresses(addresses: &[u8]) -> Self {
        let mut mask = Self::new();
        for &address in addresses {
            mask.set(address);
        }
        mask
    }

    /// Mark `address` as responding.
    pub fn set(&mut self, address: u8) {
        if address < 128 {
            self.bytes[(address / 8) as usize] |= 1 << (address % 8);
        }
    }

    /// True when `address` responded.
    pub fn contains(&self, address: u8) -> bool {
        address < 128 && (self.bytes[(address / 8) as usize] & (1 << (address % 8))) != 0
    }

    /// Decode a scan payload; [`FrameError::InvalidLength`] for anything other
    /// than [`SCAN_MASK_LEN`] bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, FrameError> {
        if bytes.len() != SCAN_MASK_LEN {
            return Err(FrameError::InvalidLength);
        }
        let mut mask = Self::new();
        mask.bytes.copy_from_slice(bytes);
        Ok(mask)
    }
}

impl Default for ScanMask {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_round_trips_all_frame_variants_and_max_payload() {
        let mut out = [0u8; MAX_FRAME_LEN];
        let request = Frame::request(OP_WRITE, BUS_I2C_BASE, 0x20, 0x0188, &[0xAA, 0xBB]);
        let len = encode_frame(&request, &mut out).unwrap();
        assert_eq!(len, PT_OVERHEAD + 2);
        let decoded = decode_frame(&out[..len]).unwrap();
        assert_eq!(decoded, request);
        assert_eq!(decoded.register(), 0x0188);

        let full_payload = [0x5Au8; PT_MAX_PAYLOAD];
        let max_frame = Frame::raw_write(0, 0x20, &full_payload);
        let len = encode_frame(&max_frame, &mut out).unwrap();
        assert_eq!(len, MAX_FRAME_LEN);
        let decoded = decode_frame(&out[..len]).unwrap();
        assert_eq!(decoded.payload.len(), PT_MAX_PAYLOAD);

        let raw_read = Frame::raw_read(0, 0x20, 300);
        let len = encode_frame(&raw_read, &mut out).unwrap();
        let decoded = decode_frame(&out[..len]).unwrap();
        assert_eq!(decoded.opcode, OP_RAW_READ);
        assert_eq!(decoded.read_len(), 300);
        assert!(decoded.payload.is_empty());
    }

    #[test]
    fn crc_and_status_codes_are_wire_stable() {
        assert_eq!(crc16_ccitt(b""), 0xFFFF);
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(StatusCode::from_byte(0x0C), StatusCode::SessionExpired);
        assert_eq!(StatusCode::SessionExpired.as_byte(), 0x0C);
        assert_eq!(response_opcode(OP_DISCOVER), RESP_DISCOVER);
        assert_eq!(response_opcode(OP_SET_BUS_CONFIG), RESP_SET_BUS_CONFIG);
        assert_eq!(response_opcode(OP_OTA_BEGIN), RESP_OTA_BEGIN);
        assert_eq!(response_opcode(OP_RAW_READ), RESP_RAW_READ);
        assert_eq!(response_opcode(OP_RAW_WRITE), RESP_RAW_WRITE);
        let mut corrupted = [0u8; MAX_FRAME_LEN];
        let len = encode_frame(&Frame::raw_write(0, 0x20, &[1]), &mut corrupted).unwrap();
        corrupted[len - 1] ^= 0xFF;
        assert_eq!(decode_frame(&corrupted[..len]), Err(FrameError::InvalidCrc));
    }

    #[test]
    fn info_manifest_and_scan_payloads_round_trip() {
        let info = DeviceInfo {
            protocol_version: PROTOCOL_VERSION,
            supported_buses: BUS_CAP_I2C | BUS_CAP_UART | BUS_CAP_LOCAL | BUS_CAP_HOST_OTA,
            max_payload: PT_MAX_PAYLOAD as u16,
            firmware_version: 0x0002_0007,
            ota_max_chunk: 480,
            bus_count: 2,
        };
        let descs = [
            BusDescriptor {
                bus_id: 0x00,
                mode: BusMode::I2c,
                default_baud: 400_000,
                flags: 0,
            },
            BusDescriptor {
                bus_id: 0x10,
                mode: BusMode::UartFullDuplex,
                default_baud: 250_000,
                flags: 0x01,
            },
        ];
        let mut bytes = [0u8; PT_MAX_PAYLOAD];
        let n = encode_device_manifest(&info, &descs, &mut bytes).unwrap();
        assert_eq!(n, DEVICE_INFO_LEN + 2 * BUS_DESCRIPTOR_LEN);
        let mut decoded_descs = [BusDescriptor {
            bus_id: 0,
            mode: BusMode::I2c,
            default_baud: 0,
            flags: 0,
        }; 4];
        let (decoded_info, count) = decode_device_manifest(&bytes[..n], &mut decoded_descs).unwrap();
        assert_eq!(decoded_info, info);
        assert_eq!(count, 2);
        assert_eq!(&decoded_descs[..2], &descs);

        let mut mask = ScanMask::new();
        mask.set(0x20);
        mask.set(0x7F);
        let decoded = ScanMask::decode(&mask.bytes).unwrap();
        assert!(decoded.contains(0x20) && decoded.contains(0x7F));
        assert!(!decoded.contains(0x21));
    }

    #[test]
    fn bus_mode_round_trips() {
        for (byte, mode) in [
            (0u8, BusMode::I2c),
            (1, BusMode::UartFullDuplex),
            (2, BusMode::Rs485),
            (3, BusMode::UartSingleWire),
            (4, BusMode::Can),
        ] {
            assert_eq!(mode.as_byte(), byte);
            assert_eq!(BusMode::from_byte(byte), Some(mode));
        }
        assert_eq!(BusMode::from_byte(0xFF), None);
        assert_eq!(BusMode::from_byte(5), None);
    }
}
