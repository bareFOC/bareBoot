//! Cross-platform USB serial discovery and re-enumeration reconnect.
//!
//! Port discovery is deliberately separate from framing: [`SerialStream`]
//! implements `std::io::Read + std::io::Write` and can be wrapped directly in
//! a [`crate::PassthroughSession`]. On a USB re-enumeration (for example
//! `ttyACM2` → `ttyACM4`) [`SerialStream::reconnect`] matches VID, PID, serial
//! string and interface index (`if02`) instead of trusting the old device
//! path. Linux `/dev/serial/by-id/...` paths are accepted as CLI input and
//! resolved through the same identity table.

use std::boxed::Box;
use std::format;
use std::io::{Error as IoError, ErrorKind as IoErrorKind, Read, Result as IoResult, Write};
use std::string::{String, ToString};
use std::time::{Duration, Instant};
use std::vec::Vec;

use serialport::{available_ports, new as new_port, SerialPort, SerialPortInfo, SerialPortType};

use crate::session::SessionError;

/// Default CDC-ACM baud rate used by passthrough bridges.
pub const DEFAULT_BAUD: u32 = 115_200;
/// Default reply timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(500);

/// USB identity used to find a bridge again after OS device renumbering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbIdentity {
    /// USB vendor ID.
    pub vid: u16,
    /// USB product ID.
    pub pid: u16,
    /// USB serial-number string, when the device reports one.
    pub serial_number: Option<String>,
    /// Interface index parsed from `if02` (or reported by `serialport`).
    pub interface: Option<u8>,
}

/// Parsed serial endpoint: an OS path plus an optional USB identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialEndpoint {
    /// Device path (`/dev/ttyACM2`, `/dev/serial/by-id/...`, `COM3`, ...).
    pub path: String,
    /// Baud rate; defaults to [`DEFAULT_BAUD`].
    pub baud: u32,
    /// Read/write timeout.
    pub timeout: Duration,
    /// Identity resolved at open time, used for reconnect matching.
    pub identity: Option<UsbIdentity>,
}

/// Extract the `ifNN` interface hint from a path (Linux by-id names).
pub fn interface_from_path(path: &str) -> Option<u8> {
    let lower = path.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for index in 0..bytes.len().saturating_sub(2) {
        if bytes[index] == b'i' && bytes[index + 1] == b'f' {
            let digits = &path[index + 2..index + 4];
            if digits.len() == 2 && digits.bytes().all(|b| b.is_ascii_digit()) {
                return digits.parse::<u8>().ok();
            }
        }
    }
    None
}

fn serial_error(error: serialport::Error) -> SessionError {
    let kind = match error.kind() {
        serialport::ErrorKind::NoDevice => IoErrorKind::NotFound,
        serialport::ErrorKind::InvalidInput => IoErrorKind::InvalidInput,
        serialport::ErrorKind::Io(kind) => kind,
        serialport::ErrorKind::Unknown => IoErrorKind::Other,
    };
    SessionError::Io(IoError::new(kind, format!("serial port: {error}")))
}

/// Strip a `serial://` scheme and a trailing `?baud=N` hint, if present.
pub fn parse_serial_path(endpoint: &str) -> &str {
    let path = endpoint
        .strip_prefix("serial://")
        .unwrap_or(endpoint);
    path.split_once('?').map_or(path, |(path, _)| path)
}

fn parse_baud(endpoint: &str) -> u32 {
    endpoint
        .split_once('?')
        .and_then(|(_, query)| query.split('&').find_map(|part| part.strip_prefix("baud=")))
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_BAUD)
}

/// Parse and resolve an endpoint, capturing USB identity for later reconnect.
pub fn parse_serial_endpoint(
    endpoint: &str,
    timeout: Duration,
) -> Result<SerialEndpoint, SessionError> {
    let path = parse_serial_path(endpoint);
    if path.is_empty() {
        return Err(SessionError::Io(IoError::new(
            IoErrorKind::InvalidInput,
            "empty serial endpoint",
        )));
    }
    let canonical = std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string());
    let identity = identity_for_path(path).or_else(|| identity_for_path(&canonical));
    Ok(SerialEndpoint {
        // Keep the user-supplied path (e.g. a `/dev/serial/by-id/...-if02`
        // symlink): it re-resolves to the correct interface after USB
        // re-enumeration, unlike the canonical `/dev/ttyACM*` node captured
        // at open time, which may renumber onto a *different* interface.
        path: path.to_string(),
        baud: parse_baud(endpoint),
        timeout,
        identity,
    })
}

fn interface_of(info: &SerialPortInfo, path_hint: Option<u8>) -> Option<u8> {
    // `serialport` reports the interface number through the optional
    // `usbportinfo-interface` feature; older releases only expose it in the
    // port name (Linux `by-id` / `ifNN` naming).
    path_hint.or_else(|| interface_from_path(&info.port_name))
}

fn usb_identity(info: &SerialPortInfo, path: &str) -> Option<UsbIdentity> {
    match &info.port_type {
        SerialPortType::UsbPort(usb) => Some(UsbIdentity {
            vid: usb.vid,
            pid: usb.pid,
            serial_number: usb.serial_number.clone(),
            interface: interface_of(info, interface_from_path(path)),
        }),
        _ => None,
    }
}

fn identity_for_path(path: &str) -> Option<UsbIdentity> {
    let ports = available_ports().ok()?;
    let canonical = std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string());
    ports
        .iter()
        .find(|info| info.port_name == path || info.port_name == canonical)
        .and_then(|info| usb_identity(info, path))
}

fn identity_matches(identity: &UsbIdentity, info: &SerialPortInfo, path: &str) -> bool {
    match &info.port_type {
        SerialPortType::UsbPort(usb) => {
            if usb.vid != identity.vid || usb.pid != identity.pid {
                return false;
            }
            if let Some(expected) = &identity.serial_number {
                if usb.serial_number.as_deref() != Some(expected.as_str()) {
                    return false;
                }
            }
            match (identity.interface, interface_of(info, interface_from_path(path))) {
                (Some(expected), Some(found)) => {
                    // macOS reports the data interface, Windows/Linux the
                    // communication interface; recognise both numbers.
                    found == expected || found == expected + 1
                }
                // The candidate device exposes several CDC interfaces with
                // identical VID/PID/serial (e.g. `if00` control vs `if02`
                // passthrough): an unknown candidate interface must not
                // match a known expected one, or reconnect can silently
                // land on the wrong interface. Sole-candidate disambiguation
                // lives in `reconnect_once`.
                (Some(_), None) => false,
                (None, _) => true,
            }
        }
        _ => false,
    }
}

/// Resolve the `ifNN` interface index for a tty node via
/// `/dev/serial/by-id/` symlinks (Linux). Returns `None` on other
/// platforms or when no by-id entry points at the node.
fn by_id_interface_for(port_name: &str) -> Option<u8> {
    let node = port_name.rsplit('/').next()?;
    for entry in std::fs::read_dir("/dev/serial/by-id").ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let target = std::fs::read_link(entry.path()).ok()?;
        let target_name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if target_name == node {
            if let Some(iface) = interface_from_path(&name) {
                return Some(iface);
            }
        }
    }
    None
}

fn open_path(endpoint: &SerialEndpoint) -> Result<Box<dyn SerialPort>, SessionError> {
    new_port(&endpoint.path, endpoint.baud)
        .timeout(endpoint.timeout)
        .open()
        .map_err(serial_error)
}

/// A serial stream usable directly as a passthrough session transport.
pub struct SerialStream {
    port: Box<dyn SerialPort>,
    endpoint: SerialEndpoint,
}

impl SerialStream {
    /// Open a `serial://` endpoint (or a bare OS serial path).
    pub fn open(endpoint: &str) -> Result<Self, SessionError> {
        Self::open_with_timeout(endpoint, DEFAULT_TIMEOUT)
    }

    /// Open with an explicit read/write timeout.
    pub fn open_with_timeout(endpoint: &str, timeout: Duration) -> Result<Self, SessionError> {
        let endpoint = parse_serial_endpoint(endpoint, timeout)?;
        let port = open_path(&endpoint)?;
        Ok(Self { port, endpoint })
    }

    /// Borrow the parsed endpoint and USB identity.
    pub const fn endpoint(&self) -> &SerialEndpoint {
        &self.endpoint
    }

    /// Borrow the underlying serial port.
    pub fn port(&self) -> &dyn SerialPort {
        self.port.as_ref()
    }

    /// Find and open the currently attached port matching the captured USB
    /// identity; falls back to the original path when no identity is known.
    ///
    /// A multi-interface bridge (control `if00` + passthrough `if02`, same
    /// VID/PID/serial) must reconnect to the *same* interface: candidates
    /// are first filtered by VID/PID/serial, then disambiguated by
    /// interface (including the by-id symlink `ifNN` on Linux). When the
    /// endpoint path is a by-id symlink it re-resolves correctly on its
    /// own and is tried before the identity search.
    pub fn reconnect_once(&mut self) -> Result<(), SessionError> {
        // Fast path: the original endpoint path (by-id symlinks re-resolve
        // to the current node after re-enumeration).
        if self.endpoint.path.contains("-if") {
            if let Ok(port) = open_path(&self.endpoint) {
                self.port = port;
                return Ok(());
            }
        }
        let replacement = if let Some(identity) = &self.endpoint.identity {
            let ports = available_ports().map_err(serial_error)?;
            let mut candidates: Vec<&SerialPortInfo> = ports
                .iter()
                .filter(|info| identity_matches(identity, info, &info.port_name) || {
                    // `identity_matches` rejects unknown-interface
                    // candidates when an interface is expected; collect
                    // VID/PID/serial matches here and disambiguate below.
                    matches!(&info.port_type, SerialPortType::UsbPort(usb)
                        if usb.vid == identity.vid && usb.pid == identity.pid
                        && identity.serial_number.as_deref().is_none_or(|s| usb.serial_number.as_deref() == Some(s)))
                })
                .collect();
            if candidates.len() > 1 {
                if let Some(expected) = identity.interface {
                    candidates.retain(|info| {
                        let found = interface_of(info, None)
                            .or_else(|| by_id_interface_for(&info.port_name));
                        matches!(found, Some(f) if f == expected || f == expected + 1)
                    });
                }
            }
            let found = if candidates.len() == 1 {
                Some(candidates[0].port_name.clone())
            } else if candidates.is_empty() {
                ports
                    .iter()
                    .find(|info| identity_matches(identity, info, &info.port_name))
                    .map(|info| info.port_name.clone())
            } else {
                None
            };
            let Some(path) = found else {
                return Err(SessionError::Io(IoError::new(
                    IoErrorKind::NotFound,
                    "matching USB serial port not found",
                )));
            };
            let mut endpoint = self.endpoint.clone();
            endpoint.path = path;
            open_path(&endpoint)?
        } else {
            open_path(&self.endpoint)?
        };
        self.port = replacement;
        Ok(())
    }

    /// Retry [`Self::reconnect_once`] until `timeout` elapses.
    pub fn reconnect_within(&mut self, timeout: Duration) -> Result<(), SessionError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.reconnect_once() {
                Ok(()) => return Ok(()),
                Err(error) => {
                    if Instant::now() >= deadline {
                        return Err(error);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
}

impl Read for SerialStream {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        self.port.read(buf)
    }
}

impl Write for SerialStream {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.port.write(buf)
    }

    fn flush(&mut self) -> IoResult<()> {
        self.port.flush()
    }
}

/// Convenience wrapper matching the host-session style.
pub fn open_serial(endpoint: &str) -> Result<SerialStream, SessionError> {
    SerialStream::open(endpoint)
}

/// Timeout-aware convenience wrapper.
pub fn open_serial_with_timeout(
    endpoint: &str,
    timeout: Duration,
) -> Result<SerialStream, SessionError> {
    SerialStream::open_with_timeout(endpoint, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_endpoints_and_interfaces() {
        assert_eq!(parse_serial_path("serial:///dev/ttyACM2"), "/dev/ttyACM2");
        assert_eq!(parse_serial_path("/dev/ttyACM2"), "/dev/ttyACM2");
        assert_eq!(interface_from_path("usb-ABC_DEF_123-if02-port0"), Some(2));
        assert_eq!(interface_from_path("/dev/ttyACM2"), None);
        assert_eq!(parse_baud("serial:///dev/ttyACM2?baud=921600"), 921_600);
        let endpoint = parse_serial_endpoint("serial:///dev/ttyACM2", DEFAULT_TIMEOUT).unwrap();
        assert_eq!(endpoint.path, "/dev/ttyACM2");
        assert_eq!(endpoint.baud, DEFAULT_BAUD);
    }

    #[test]
    fn identity_matching_checks_vid_pid_serial_and_interface() {
        let identity = UsbIdentity {
            vid: 0x1D50,
            pid: 0x614F,
            serial_number: Some("ABC123".into()),
            interface: Some(2),
        };
        let info = SerialPortInfo {
            port_name: "/dev/serial/by-id/usb-ABC_DEF_123-if02-port0".into(),
            port_type: SerialPortType::UsbPort(serialport::UsbPortInfo {
                vid: 0x1D50,
                pid: 0x614F,
                serial_number: Some("ABC123".into()),
                manufacturer: None,
                product: None,
                interface: Some(2),
            }),
        };
        assert!(identity_matches(&identity, &info, &info.port_name));
        let mut wrong = info.clone();
        if let SerialPortType::UsbPort(usb) = &mut wrong.port_type {
            usb.pid = 0x0001;
        }
        assert!(!identity_matches(&identity, &wrong, &wrong.port_name));
    }
}
