//! Device-side bus seam and the local control table.
//!
//! The server never talks to a peripheral directly. [`BusAccess`] is the only
//! trait an application must implement. The raw-transfer methods have default
//! implementations returning [`StatusCode::UnsupportedOpcode`], so v1.0
//! implementors keep compiling without changes.

use crate::codec::{
    StatusCode, DEFAULT_WATCHDOG_MS, LOCAL_REG_CAPABILITIES, LOCAL_REG_ERROR_FLAGS,
    LOCAL_REG_FIRMWARE_VERSION, LOCAL_REG_MODE_STATE, LOCAL_REG_TEMPERATURE,
    LOCAL_REG_WATCHDOG_TIMEOUT_MS,
};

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
    }
}
