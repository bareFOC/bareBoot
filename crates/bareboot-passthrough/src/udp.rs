//! UDP datagram transport (default port 7779).
//!
//! `UdpStream` implements `std::io::Read + std::io::Write` over UDP
//! datagrams, so [`crate::PassthroughSession`] needs no UDP-specific code.
//! Writes are coalesced into one datagram per complete passthrough frame;
//! reads hand out bytes from the last received datagram before reading the
//! next one.

use std::format;
use std::io::{Error as IoError, ErrorKind as IoErrorKind, Read, Result as IoResult, Write};
use std::net::{SocketAddr, UdpSocket};
use std::vec::Vec;
use std::vec;
use std::time::Duration;

use crate::codec::{PROTOCOL_VERSION, PT_MAX_PAYLOAD, PT_OVERHEAD, PT_SYNC};
use crate::session::SessionError;

/// Default UDP port of hub/bridge passthrough endpoints.
pub const DEFAULT_UDP_PORT: u16 = 7779;
const DATAGRAM_SIZE: usize = 4096;

/// Strip a `udp://` scheme from an endpoint string.
pub fn parse_udp_endpoint(endpoint: &str) -> &str {
    endpoint.strip_prefix("udp://").unwrap_or(endpoint)
}

/// Resolve `host[:port]` (port defaults to [`DEFAULT_UDP_PORT`]).
pub fn resolve_udp_addr(endpoint: &str) -> Result<SocketAddr, SessionError> {
    let target = parse_udp_endpoint(endpoint);
    let (host, port) = match target.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && !port.is_empty() => {
            let port = port.parse::<u16>().map_err(|_| {
                SessionError::Io(IoError::new(IoErrorKind::InvalidInput, "invalid UDP port"))
            })?;
            (host, port)
        }
        _ => (target, DEFAULT_UDP_PORT),
    };
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let mut addresses = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        vec![SocketAddr::new(ip, port)].into_iter()
    } else {
        std::net::ToSocketAddrs::to_socket_addrs(format!("{host}:{port}").as_str())
            .map_err(|e| SessionError::Io(IoError::new(IoErrorKind::InvalidInput, e)))?
    };
    let address = addresses
        .find(|addr| addr.is_ipv4())
        .or_else(|| addresses.next())
        .ok_or_else(|| {
            SessionError::Io(IoError::new(
                IoErrorKind::InvalidInput,
                "could not resolve UDP host",
            ))
        })?;
    Ok(SocketAddr::new(address.ip(), port))
}

/// Byte-stream adapter over UDP datagrams.
pub struct UdpStream {
    socket: UdpSocket,
    rx: Vec<u8>,
    rx_pos: usize,
    tx: Vec<u8>,
}

impl UdpStream {
    /// Bind an ephemeral local port and connect to `host[:port]`.
    pub fn new(remote: &str) -> Result<Self, SessionError> {
        Self::with_timeout(remote, Duration::from_millis(500))
    }

    /// As [`Self::new`], with an explicit socket read timeout.
    pub fn with_timeout(remote: &str, timeout: Duration) -> Result<Self, SessionError> {
        let remote = resolve_udp_addr(remote)?;
        let socket = UdpSocket::bind("0.0.0.0:0")
            .map_err(|e| SessionError::Io(IoError::new(IoErrorKind::AddrInUse, e)))?;
        socket
            .connect(remote)
            .map_err(|e| SessionError::Io(IoError::new(IoErrorKind::InvalidInput, e)))?;
        socket
            .set_read_timeout(Some(timeout))
            .map_err(SessionError::Io)?;
        Ok(Self {
            socket,
            rx: vec![0u8; DATAGRAM_SIZE],
            rx_pos: DATAGRAM_SIZE,
            tx: Vec::new(),
        })
    }

    /// Bind a specific local address and connect to a remote address.
    pub fn bound(local: SocketAddr, remote: SocketAddr) -> Result<Self, SessionError> {
        let socket = UdpSocket::bind(local).map_err(SessionError::Io)?;
        socket.connect(remote).map_err(SessionError::Io)?;
        Ok(Self {
            socket,
            rx: vec![0u8; DATAGRAM_SIZE],
            rx_pos: DATAGRAM_SIZE,
            tx: Vec::new(),
        })
    }

    /// Borrow the underlying socket (e.g. to change its timeout).
    pub const fn socket(&self) -> &UdpSocket {
        &self.socket
    }

    /// Change the socket read timeout.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), SessionError> {
        self.socket.set_read_timeout(timeout).map_err(SessionError::Io)
    }
}

/// Number of bytes of a complete passthrough frame at the front of `bytes`.
fn complete_frame_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < PT_OVERHEAD || bytes[0] != PT_SYNC || bytes[1] != PROTOCOL_VERSION {
        return None;
    }
    let payload = bytes[7] as usize;
    if payload > PT_MAX_PAYLOAD {
        return None;
    }
    let total = PT_OVERHEAD + payload;
    (bytes.len() >= total).then_some(total)
}

impl Read for UdpStream {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        if self.rx_pos >= self.rx.len() {
            let n = match self.socket.recv(&mut self.rx) {
                Ok(n) => n,
                Err(error)
                    if matches!(
                        error.kind(),
                        IoErrorKind::WouldBlock | IoErrorKind::TimedOut
                    ) =>
                {
                    return Err(IoError::new(IoErrorKind::TimedOut, error));
                }
                Err(error) => return Err(error),
            };
            self.rx_pos = 0;
            self.rx.truncate(n);
        }
        let n = buf.len().min(self.rx.len() - self.rx_pos);
        buf[..n].copy_from_slice(&self.rx[self.rx_pos..self.rx_pos + n]);
        self.rx_pos += n;
        if self.rx_pos >= self.rx.len() {
            self.rx.resize(DATAGRAM_SIZE, 0);
            self.rx_pos = DATAGRAM_SIZE;
        }
        Ok(n)
    }
}

impl Write for UdpStream {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.tx.extend_from_slice(buf);
        while let Some(len) = complete_frame_len(&self.tx) {
            self.socket.send(&self.tx[..len])?;
            self.tx.drain(..len);
        }
        // Avoid unbounded growth if a partial frame never completes.
        if self.tx.len() > DATAGRAM_SIZE {
            self.flush()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        if !self.tx.is_empty() {
            self.socket.send(&self.tx)?;
            self.tx.clear();
        }
        Ok(())
    }
}

/// Convenience wrapper matching the serial-session style.
pub fn open_udp(endpoint: &str, timeout: Duration) -> Result<UdpStream, SessionError> {
    UdpStream::with_timeout(endpoint, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{encode_frame, Frame, OP_PING};
    use std::string::ToString;

    #[test]
    fn parses_default_and_explicit_ports() {
        assert_eq!(DEFAULT_UDP_PORT, 7779);
        assert_eq!(parse_udp_endpoint("udp://10.42.0.2:7779"), "10.42.0.2:7779");
        assert_eq!(resolve_udp_addr("udp://127.0.0.1").unwrap().port(), 7779);
        assert_eq!(resolve_udp_addr("udp://127.0.0.1:9999").unwrap().port(), 9999);
    }

    #[test]
    fn datagram_stream_carries_a_complete_frame() {
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let receiver_addr = receiver.local_addr().unwrap();
        let mut sender = UdpStream::new(&receiver_addr.to_string()).unwrap();
        let mut frame_bytes = [0u8; 64];
        let len = encode_frame(&Frame::request(OP_PING, 0, 0x20, 0, &[]), &mut frame_bytes).unwrap();
        sender.write_all(&frame_bytes[..len]).unwrap();
        sender.flush().unwrap();

        let mut received = [0u8; 128];
        let n = receiver.recv(&mut received).unwrap();
        assert_eq!(&received[..n], &frame_bytes[..len]);

        // Feed the datagram back through a connected UdpStream reader.
        let mut back = UdpStream::bound(
            "127.0.0.1:0".parse().unwrap(),
            receiver_addr,
        )
        .unwrap();
        receiver.send_to(&received[..n], back.socket().local_addr().unwrap()).unwrap();
        let mut read_back = [0u8; 64];
        let read = back.read(&mut read_back).unwrap();
        assert_eq!(&read_back[..read], &frame_bytes[..len]);
    }
}
