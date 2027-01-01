//! Device-side bus seam and the local control table.
//!
//! The server never talks to a peripheral directly. [`BusAccess`] is the only
//! trait an application must implement. The raw-transfer methods have default
//! implementations returning [`StatusCode::UnsupportedOpcode`], so v1.0
//! implementors keep compiling without changes.

use crate::codec::{
    BusDescriptor, BusMode, StatusCode, DEFAULT_WATCHDOG_MS, LOCAL_REG_CAPABILITIES,
    LOCAL_REG_ERROR_FLAGS, LOCAL_REG_FIRMWARE_VERSION, LOCAL_REG_MODE_STATE, LOCAL_REG_TEMPERATURE,
    LOCAL_REG_WATCHDOG_TIMEOUT_MS,
};

/// Optional host-board self-update OTA backend trait (v2 `OP_OTA_*`).
pub trait HostOtaPort {
    /// Maximum OTA chunk payload accepted per [`Self::ota_write`] call.
    fn ota_max_chunk(&self) -> u16;
    /// Prepare inactive flash slot for receiving `total_size` bytes with `crc32`.
    fn ota_begin(&mut self, total_size: u32, crc32: u32, target_slot: u8)
        -> Result<(), StatusCode>;
    /// Idempotently write `chunk` at byte `offset` within the staged image.
    fn ota_write(&mut self, offset: u32, chunk: &[u8]) -> Result<(), StatusCode>;
    /// Verify full staged image against `crc32` and mark inactive slot bootable.
    fn ota_commit(&mut self, crc32: u32) -> Result<(), StatusCode>;
    /// Schedule/trigger reboot into the newly committed image.
    fn ota_reboot(&mut self) -> Result<(), StatusCode>;
}

/// Minimal device-side seam between the passthrough server and the bus owner.
pub trait BusAccess {
    /// Bitmask of routed bus classes, built from `BUS_CAP_*`.
    fn supported_buses(&self) -> u32;

    /// Flight-controller firmware version reported by `GET_INFO`.
    fn firmware_version(&self) -> u32;

    /// Read from the flight controller's local control table (bus `0xF0`).
    fn local_read(&mut self, reg: u16, out: &mut [u8]) -> Result<(), StatusCode>;

    /// Write to the flight controller's local control table (bus `0xF0`).
    fn local_write(&mut self, reg: u16, bytes: &[u8]) -> Result<(), StatusCode>;

    /// Write `bytes` to `reg` of `node` on `bus`.
    fn write(
        &mut self,
        bus: u8,
        node: u8,
        reg: u16,
        bytes: &[u8],
    ) -> Result<(), StatusCode>;

    /// Read `out.len()` bytes from `reg` of `node` on `bus`.
    fn read(&mut self, bus: u8, node: u8, reg: u16, out: &mut [u8]) -> Result<(), StatusCode>;

    /// Dispatch a prebuilt raw packet as one atomic bus transaction.
    fn send_packet(&mut self, bus: u8, packet: &[u8]) -> Result<(), StatusCode>;

    /// Fill `mask` with responding 7-bit I2C addresses on `bus`.
    fn scan_i2c(&mut self, bus: u8, mask: &mut [u8; 16]) -> Result<(), StatusCode>;

    /// Broadcast `REG_TORQUE_ENABLE = 0` to every actuator bus.
    fn broadcast_disarm(&mut self) -> Result<(), StatusCode>;

    /// True only when the FC and every downstream node report torque disabled.
    fn all_disarmed(&mut self) -> bool;

    /// Called on mode transitions so the application can suspend or resume
    /// normal flight-control bus access and restore bus roles.
    fn set_passthrough_active(&mut self, active: bool);

    /// Write raw `payload` bytes to `node` on `bus` with no register prefix.
    ///
    /// v1.1 addition. The default keeps existing v1.0 implementors compiling;
    /// `OP_RAW_WRITE` then returns `UnsupportedOpcode` on those devices.
    fn raw_write(&mut self, _bus: u8, _node: u8, _payload: &[u8]) -> Result<(), StatusCode> {
        Err(StatusCode::UnsupportedOpcode)
    }

    /// Read up to `out.len()` raw bytes from `node` on `bus`.
    ///
    /// Returns the number of bytes actually read. The default keeps existing
    /// v1.0 implementors compiling.
    fn raw_read(&mut self, _bus: u8, _node: u8, _out: &mut [u8]) -> Result<usize, StatusCode> {
        Err(StatusCode::UnsupportedOpcode)
    }

    /// Report the electrical/framing mode for `bus`, or `None` if unpopulated.
    fn bus_mode(&self, _bus: u8) -> Option<BusMode> {
        None
    }

    /// Configure the baud rate for `bus` (UART / RS-485 / single-wire / CAN).
    fn set_bus_baud(&mut self, _bus: u8, _baud: u32) -> Result<(), StatusCode> {
        Err(StatusCode::UnsupportedOpcode)
    }

    /// Return the configured baud rate for `bus`, if supported.
    fn bus_baud(&self, _bus: u8) -> Option<u32> {
        None
    }

    /// Configure the transaction timeout (ms) for `bus`.
    fn set_bus_timeout_ms(&mut self, _bus: u8, _timeout_ms: u16) -> Result<(), StatusCode> {
        Err(StatusCode::UnsupportedOpcode)
    }

    /// Return the configured transaction timeout (ms) for `bus`, if supported.
    fn bus_timeout_ms(&self, _bus: u8) -> Option<u16> {
        None
    }

    /// Fill `out` with [`BusDescriptor`] entries for all populated downstream buses.
    ///
    /// Returns the number of descriptors written.
    fn bus_descriptors(&self, _out: &mut [BusDescriptor]) -> usize {
        0
    }

    /// Atomically configure `baud` and `timeout_ms` for `bus` (`OP_SET_BUS_CONFIG`).
    fn configure_bus(
        &mut self,
        _bus: u8,
        _baud: u32,
        _timeout_ms: u16,
    ) -> Result<(), StatusCode> {
        Err(StatusCode::UnsupportedOpcode)
    }

    /// Maximum host OTA chunk size reported in [`crate::DeviceInfo::ota_max_chunk`].
    fn ota_max_chunk(&self) -> u16 {
        0
    }

    /// Begin a host board OTA update (`OP_OTA_BEGIN`).
    fn ota_begin(
        &mut self,
        _total_size: u32,
        _crc32: u32,
        _target_slot: u8,
    ) -> Result<(), StatusCode> {
        Err(StatusCode::UnsupportedOpcode)
    }

    /// Write an idempotent host board OTA chunk (`OP_OTA_WRITE`).
    fn ota_write(&mut self, _offset: u32, _chunk: &[u8]) -> Result<(), StatusCode> {
        Err(StatusCode::UnsupportedOpcode)
    }

    /// Verify and commit the staged host board OTA image (`OP_OTA_COMMIT`).
    fn ota_commit(&mut self, _crc32: u32) -> Result<(), StatusCode> {
        Err(StatusCode::UnsupportedOpcode)
    }

    /// Reboot the host board into the newly committed OTA image (`OP_OTA_REBOOT`).
    fn ota_reboot(&mut self) -> Result<(), StatusCode> {
        Err(StatusCode::UnsupportedOpcode)
    }
}

/// Strip leading TX-echo bytes captured on a dual-pin single-wire UART bus.
///
/// Dual-pin single-wire UART ties separate `TX` and `RX` pins externally (via
/// open-drain TX or diode/resistor tie), so the receiver hears every transmitted
/// byte. Returns the slice of `rx` starting immediately after the echoed TX
/// prefix (`tx_len` bytes), or an empty slice if fewer than `tx_len` bytes were
/// received so far.
pub fn strip_tx_echo(tx_len: usize, rx: &[u8]) -> &[u8] {
    if tx_len >= rx.len() {
        &[]
    } else {
        &rx[tx_len..]
    }
}

/// Strip leading TX-echo bytes only when they match `tx` byte-for-byte.
///
/// Returns `Ok(response_slice)` when the echo matches (or `tx` is longer than
/// `rx` and all available bytes match, yielding `&[]`). Returns `Err(index)`
/// on the first mismatched echo byte so firmware can surface bus contention.
pub fn verify_and_strip_tx_echo<'a>(tx: &[u8], rx: &'a [u8]) -> Result<&'a [u8], usize> {
    let cmp_len = tx.len().min(rx.len());
    for i in 0..cmp_len {
        if tx[i] != rx[i] {
            return Err(i);
        }
    }
    Ok(strip_tx_echo(tx.len(), rx))
}

/// RS-485 DE/RE transceiver turnaround timing guard (in microseconds).
///
/// Helps half-duplex UART firmware wait for the final stop bit and transceiver
/// settle time before deasserting `DE` (switching from TX to RX) or after
/// asserting `DE` (switching from RX to TX).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rs485Turnaround {
    /// Guard time before sending the first byte after asserting `DE` (µs).
    pub pre_tx_us: u32,
    /// Guard time after the last byte's shift register empties before releasing `DE` (µs).
    pub post_tx_us: u32,
}

impl Rs485Turnaround {
    /// Create a symmetric turnaround guard (`turnaround_us` both pre-TX and post-TX).
    pub const fn symmetric(turnaround_us: u32) -> Self {
        Self {
            pre_tx_us: turnaround_us,
            post_tx_us: turnaround_us,
        }
    }

    /// Approximate duration of one 8N1 UART character (10 bits) in microseconds.
    pub const fn byte_time_us(baud: u32) -> u32 {
        if baud == 0 {
            return 0;
        }
        // Round up so slow baud rates never underestimate shift time.
        (10_000_000u64).div_ceil(baud as u64) as u32
    }

    /// Effective post-TX wait (in µs) covering one trailing byte-time plus `post_tx_us`.
    pub const fn tx_release_delay_us(&self, baud: u32) -> u32 {
        Self::byte_time_us(baud).saturating_add(self.post_tx_us)
    }
}

/// Flight-controller-local control table exposed on bus `0xF0`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalControlTable {
    mode_state: u8,
    firmware_version: u32,
    capabilities: u32,
    error_flags: u32,
    temperature_c: f32,
    watchdog_ms: u16,
    fc_armed: bool,
}

impl LocalControlTable {
    /// Create a local table with application-supplied identity values.
    pub const fn new(firmware_version: u32, capabilities: u32) -> Self {
        Self {
            mode_state: 0,
            firmware_version,
            capabilities,
            error_flags: 0,
            temperature_c: 0.0,
            watchdog_ms: DEFAULT_WATCHDOG_MS,
            fc_armed: false,
        }
    }

    /// Current mode state byte (`0` normal, `1` passthrough).
    pub const fn mode_state(&self) -> u8 {
        self.mode_state
    }

    /// Set the mode state byte (called by the safety FSM).
    pub fn set_mode_state(&mut self, active: bool) {
        self.mode_state = if active { 1 } else { 0 };
    }

    /// FC arm state; `true` blocks passthrough entry.
    pub const fn fc_armed(&self) -> bool {
        self.fc_armed
    }

    /// Set the FC arm state.
    pub fn set_fc_armed(&mut self, armed: bool) {
        self.fc_armed = armed;
    }

    /// Publish thermal telemetry in degrees Celsius.
    pub fn set_temperature_c(&mut self, celsius: f32) {
        self.temperature_c = celsius;
    }

    /// Publish the FC error bitmask.
    pub fn set_error_flags(&mut self, flags: u32) {
        self.error_flags = flags;
    }

    /// Configure the watchdog timeout (milliseconds); zero reverts to default.
    pub fn set_watchdog_ms(&mut self, ms: u16) {
        self.watchdog_ms = if ms == 0 { DEFAULT_WATCHDOG_MS } else { ms };
    }

    /// Currently configured watchdog timeout.
    pub const fn watchdog_ms(&self) -> u16 {
        self.watchdog_ms
    }

    /// Read a local control-table register.
    pub fn read(&self, reg: u16, out: &mut [u8]) -> Result<(), StatusCode> {
        match reg {
            LOCAL_REG_MODE_STATE => {
                if out.is_empty() {
                    return Err(StatusCode::InvalidLength);
                }
                out[0] = self.mode_state;
            }
            LOCAL_REG_FIRMWARE_VERSION => {
                if out.len() < 4 {
                    return Err(StatusCode::InvalidLength);
                }
                out[..4].copy_from_slice(&self.firmware_version.to_le_bytes());
            }
            LOCAL_REG_CAPABILITIES => {
                if out.len() < 4 {
                    return Err(StatusCode::InvalidLength);
                }
                out[..4].copy_from_slice(&self.capabilities.to_le_bytes());
            }
            LOCAL_REG_ERROR_FLAGS => {
                if out.len() < 4 {
                    return Err(StatusCode::InvalidLength);
                }
                out[..4].copy_from_slice(&self.error_flags.to_le_bytes());
            }
            LOCAL_REG_TEMPERATURE => {
                if out.len() < 4 {
                    return Err(StatusCode::InvalidLength);
                }
                out[..4].copy_from_slice(&self.temperature_c.to_le_bytes());
            }
            LOCAL_REG_WATCHDOG_TIMEOUT_MS => {
                if out.len() < 2 {
                    return Err(StatusCode::InvalidLength);
                }
                out[..2].copy_from_slice(&self.watchdog_ms.to_le_bytes());
            }
            _ => return Err(StatusCode::InvalidBus),
        }
        Ok(())
    }

    /// Write a local control-table register. Only the watchdog timeout is
    /// host-writable; mode state is owned by the safety FSM.
    pub fn write(&mut self, reg: u16, bytes: &[u8]) -> Result<(), StatusCode> {
        match reg {
            LOCAL_REG_WATCHDOG_TIMEOUT_MS => {
                if bytes.len() < 2 {
                    return Err(StatusCode::InvalidLength);
                }
                self.set_watchdog_ms(u16::from_le_bytes([bytes[0], bytes[1]]));
            }
            _ => return Err(StatusCode::InvalidBus),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_table_exposes_identity_and_mode() {
        let mut local = LocalControlTable::new(0x0002_0007, 0x0B);
        assert_eq!(local.mode_state(), 0);
        local.set_mode_state(true);
        assert_eq!(local.mode_state(), 1);
        let mut out = [0u8; 4];
        local.read(LOCAL_REG_MODE_STATE, &mut out).unwrap();
        assert_eq!(out[0], 1);
        local.read(LOCAL_REG_FIRMWARE_VERSION, &mut out).unwrap();
        assert_eq!(u32::from_le_bytes(out), 0x0002_0007);
        local.write(LOCAL_REG_WATCHDOG_TIMEOUT_MS, &750u16.to_le_bytes()).unwrap();
        assert_eq!(local.watchdog_ms(), 750);
        assert_eq!(local.read(0x1234, &mut out), Err(StatusCode::InvalidBus));
    }

    #[test]
    fn legacy_bus_access_needs_no_raw_methods() {
        struct Legacy;
        impl BusAccess for Legacy {
            fn supported_buses(&self) -> u32 {
                0
            }
            fn firmware_version(&self) -> u32 {
                0
            }
            fn local_read(&mut self, _: u16, _: &mut [u8]) -> Result<(), StatusCode> {
                Err(StatusCode::InvalidBus)
            }
            fn local_write(&mut self, _: u16, _: &[u8]) -> Result<(), StatusCode> {
                Err(StatusCode::InvalidBus)
            }
            fn write(&mut self, _: u8, _: u8, _: u16, _: &[u8]) -> Result<(), StatusCode> {
                Err(StatusCode::InvalidBus)
            }
            fn read(&mut self, _: u8, _: u8, _: u16, _: &mut [u8]) -> Result<(), StatusCode> {
                Err(StatusCode::InvalidBus)
            }
            fn send_packet(&mut self, _: u8, _: &[u8]) -> Result<(), StatusCode> {
                Err(StatusCode::InvalidBus)
            }
            fn scan_i2c(&mut self, _: u8, _: &mut [u8; 16]) -> Result<(), StatusCode> {
                Err(StatusCode::InvalidBus)
            }
            fn broadcast_disarm(&mut self) -> Result<(), StatusCode> {
                Ok(())
            }
            fn all_disarmed(&mut self) -> bool {
                true
            }
            fn set_passthrough_active(&mut self, _: bool) {}
        }
        let mut legacy = Legacy;
        assert_eq!(
            legacy.raw_write(0, 0, &[1]),
            Err(StatusCode::UnsupportedOpcode)
        );
        assert_eq!(legacy.raw_read(0, 0, &mut [0; 4]), Err(StatusCode::UnsupportedOpcode));
        assert_eq!(legacy.bus_mode(0), None);
        assert_eq!(legacy.set_bus_baud(0, 115_200), Err(StatusCode::UnsupportedOpcode));
        assert_eq!(legacy.bus_baud(0), None);
        assert_eq!(legacy.set_bus_timeout_ms(0, 100), Err(StatusCode::UnsupportedOpcode));
        assert_eq!(legacy.bus_timeout_ms(0), None);
    }

    #[test]
    fn single_wire_echo_stripping_handles_prefix_and_contention() {
        let tx = [0xFF, 0xFF, 0x01, 0x04];
        let rx = [0xFF, 0xFF, 0x01, 0x04, 0xAA, 0xBB];
        assert_eq!(strip_tx_echo(tx.len(), &rx), &[0xAA, 0xBB]);
        assert_eq!(strip_tx_echo(10, &rx), &[]);
        assert_eq!(verify_and_strip_tx_echo(&tx, &rx), Ok(&[0xAA, 0xBB][..]));
        assert_eq!(verify_and_strip_tx_echo(&tx, &rx[..2]), Ok(&[][..]));
        let collided = [0xFF, 0xFE, 0x01, 0x04, 0xAA];
        assert_eq!(verify_and_strip_tx_echo(&tx, &collided), Err(1));
    }

    #[test]
    fn rs485_turnaround_computes_byte_time_and_release_delay() {
        let guard = Rs485Turnaround::symmetric(20);
        assert_eq!(Rs485Turnaround::byte_time_us(1_000_000), 10);
        assert_eq!(Rs485Turnaround::byte_time_us(115_200), 87);
        assert_eq!(Rs485Turnaround::byte_time_us(0), 0);
        assert_eq!(guard.tx_release_delay_us(1_000_000), 30);
    }
}
