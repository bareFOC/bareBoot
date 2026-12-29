//! `--passthrough <endpoint>` backend for `bareboot-client`.
//!
//! Katapult bootloader frames are tunneled over
//! `bareboot-passthrough::PassthroughSession` using `OP_RAW_WRITE` /
//! `OP_RAW_READ` to I2C bus 0, node `0x20`. This replaces the old
//! `0x0188` register-pointer and `0xFFFF` sentinel workarounds and keeps
//! `src/i2c.rs` a thin Linux-only secondary adapter.

use std::fmt;
use std::time::{Duration, Instant};

use bareboot_passthrough::{
    DynStream, PassthroughSession, SessionError, StatusCode, Stream, PT_MAX_PAYLOAD,
};

use crate::error::HostError;
use crate::transport::HostBus;

/// Downstream bus used by the Katapult target behind the bridge.
pub const KATAPULT_BUS: u8 = 0x00;
/// I2C node address of the Katapult target.
pub const KATAPULT_NODE: u8 = 0x20;
/// One-byte strobe that asks the target to enter its bootloader.
pub const ENTER_BOOTLOADER_STROBE: u8 = bareboot_protocol::I2C_CMD_ENTER_BOOTLOADER;

/// Host bus talking to a Katapult target through a passthrough bridge.
pub struct PassthroughBus {
    session: PassthroughSession<DynStream>,
    node: u8,
}

impl fmt::Debug for PassthroughBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PassthroughBus")
            .field("entered", &self.session.is_entered())
            .field("timeout", &self.session.timeout())
            .field("node", &self.node)
            .finish()
    }
}

impl PassthroughBus {
    /// Wrap a session that is already negotiating with a bridge.
    pub fn from_session(session: PassthroughSession<DynStream>) -> Self {
        Self {
            session,
            node: KATAPULT_NODE,
        }
    }

    /// Override the downstream 7-bit I2C node address (default: [`KATAPULT_NODE`] `0x20`).
    pub fn with_node(mut self, node: u8) -> Self {
        self.node = node;
        self
    }

    /// Returns the downstream 7-bit I2C node address targeted by this bus.
    pub fn node(&self) -> u8 {
        self.node
    }

    /// Updates the downstream 7-bit I2C node address targeted by this bus.
    pub fn set_node(&mut self, node: u8) {
        self.node = node;
    }

    /// Wrap any byte stream (used by tests and custom CLI front-ends).
    pub fn from_stream(io: impl Stream + 'static, timeout: Duration) -> Self {
        Self::from_session(PassthroughSession::with_timeout(DynStream::new(io), timeout))
    }

    /// Borrow the underlying passthrough session.
    pub fn session(&self) -> &PassthroughSession<DynStream> {
        &self.session
    }

    /// Mutably borrow the underlying passthrough session.
    pub fn session_mut(&mut self) -> &mut PassthroughSession<DynStream> {
        &mut self.session
    }

    /// Consume the bus and return its session.
    pub fn into_session(self) -> PassthroughSession<DynStream> {
        self.session
    }

    /// Enter passthrough mode (the bridge disarms its actuator buses).
    pub fn enter(&mut self) -> Result<(), HostError> {
        self.session
            .enter()
            .map_err(|e| HostError(format!("passthrough enter: {e}")))?;
        std::thread::sleep(Duration::from_millis(50));
        Ok(())
    }

    /// Leave passthrough mode; the bridge disarms every bus on exit.
    pub fn exit(&mut self) -> Result<(), HostError> {
        self.session
            .exit()
            .map_err(|e| HostError(format!("passthrough exit: {e}")))
    }

    /// Send the one-byte `I2C_CMD_ENTER_BOOTLOADER` strobe to node `0x20`.
    /// Sends a second strobe after a short settle (ignoring `BusNak`, which
    /// indicates the first strobe already reset the target into BareBoot) in
    /// case the first write flushed an in-flight bus phase.
    pub fn enter_bootloader(&mut self) -> Result<(), HostError> {
        self.ensure_session()?;
        let deadline = Instant::now() + Duration::from_millis(500);
        self.write_raw(&[ENTER_BOOTLOADER_STROBE], deadline)?;
        // Give the target MCU time to reset, initialize clocks/flash, and
        // bring up its I2C2 target before sending CONNECT; polling at 20 ms
        // hits the peripheral mid-init and can wedge no-stretch transactions.
        std::thread::sleep(Duration::from_millis(250));
        Ok(())
    }

    fn ensure_session(&mut self) -> Result<(), HostError> {
        if self.session.is_entered() {
            Ok(())
        } else {
            self.enter()
        }
    }

    fn write_raw(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), HostError> {
        loop {
            match self.session.raw_write(KATAPULT_BUS, self.node, bytes) {
                Ok(()) => return Ok(()),
                Err(SessionError::Status(StatusCode::SessionExpired)) => {
                    self.session.enter().map_err(map_session)?;
                }
                Err(SessionError::Io(_)) if Instant::now() < deadline => {
                    self.reconnect_and_reenter(deadline)?;
                }
                Err(error) if retryable(&error) && Instant::now() < deadline => {
                    pause();
                }
                Err(error) => return Err(map_session(error)),
            }
        }
    }

    fn read_raw(&mut self, len: u16, out: &mut [u8], deadline: Instant) -> Result<usize, HostError> {
        loop {
            match self.session.raw_read(KATAPULT_BUS, self.node, len, out) {
                Ok(n) => return Ok(n),
                Err(SessionError::Status(StatusCode::SessionExpired)) => {
                    self.session.enter().map_err(map_session)?;
                }
                Err(SessionError::Io(_)) if Instant::now() < deadline => {
                    self.reconnect_and_reenter(deadline)?;
                }
                Err(error) if retryable(&error) && Instant::now() < deadline => {
                    pause();
                }
                Err(error) => return Err(map_session(error)),
            }
        }
    }

    /// USB-drop recovery (mirrors `hil-runner::PassthroughBus::call`): reconnect
    /// the underlying stream by USB identity, bounded by the remaining exchange
    /// deadline (capped at ~5 s), then re-enter the passthrough session so the
    /// caller can retry the in-flight raw op. Non-serial streams reconnect as a
    /// no-op (see `DynStream::reconnect_within`); a persistent failure surfaces
    /// via the re-enter/op error, still bounded by the exchange deadline.
    fn reconnect_and_reenter(&mut self, deadline: Instant) -> Result<(), HostError> {
        let now = Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        let budget = remaining.min(Duration::from_secs(5));
        self.session
            .io_mut()
            .reconnect_within(budget)
            .map_err(map_session)?;
        self.session.enter().map_err(map_session)
    }
}

fn retryable(error: &SessionError) -> bool {
    matches!(
        error,
        SessionError::Status(StatusCode::BusNak | StatusCode::BusTimeout)
    )
}

fn map_session(error: SessionError) -> HostError {
    HostError(format!("passthrough transport: {error}"))
}

#[cfg(not(target_arch = "wasm32"))]
fn pause() {
    std::thread::sleep(Duration::from_millis(5));
}

#[cfg(target_arch = "wasm32")]
fn pause() {}

impl HostBus for PassthroughBus {
    fn exchange(&mut self, frame: &[u8], timeout: Duration) -> Result<Vec<u8>, HostError> {
        if frame.len() > PT_MAX_PAYLOAD {
            return Err(HostError(format!(
                "Katapult frame of {} bytes exceeds the passthrough MTU of {PT_MAX_PAYLOAD}",
                frame.len()
            )));
        }
        self.ensure_session()?;
        let deadline = Instant::now() + timeout;
        self.write_raw(frame, deadline)?;

        // The bootloader serves its response buffer from byte 0 on every
        // I2C read transaction (TX position resets on ADDR), so the whole
        // reply must be pulled in a single transaction — split
        // header/tail reads would restart the frame every time. One
        // `read_raw` of the passthrough MTU per attempt; `scan` extracts
        // the frame (any trailing padding is discarded with the buffer).
        let mut received: Vec<u8> = Vec::new();
        loop {
            if !received.is_empty() {
                match bareboot_protocol::scan(&received) {
                    bareboot_protocol::FrameParse::Complete { frame_len, .. } => {
                        return Ok(received[..frame_len].to_vec());
                    }
                    bareboot_protocol::FrameParse::Invalid { drop } => {
                        if drop == 0 || drop > received.len() {
                            received.clear();
                        } else {
                            received.drain(..drop);
                        }
                    }
                    bareboot_protocol::FrameParse::NeedMore => {}
                }
            }
            if Instant::now() >= deadline {
                return Err(HostError("Katapult response timeout over passthrough".to_string()));
            }
            let mut chunk = [0u8; PT_MAX_PAYLOAD];
            let n = self.read_raw(PT_MAX_PAYLOAD as u16, &mut chunk, deadline)?;
            if n == 0 {
                pause();
                continue;
            }
            received.extend_from_slice(&chunk[..n]);
        }
    }
}

/// Open `serial://...`, `udp://host:7779` or a raw serial path and negotiate
/// passthrough mode on it.
///
/// This is the entry point used by `bareboot-cli --passthrough <endpoint>`.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_passthrough(endpoint: &str, timeout: Duration) -> Result<PassthroughBus, HostError> {
    use bareboot_passthrough::serial::open_serial_with_timeout;
    use bareboot_passthrough::udp::open_udp;

    let stream: DynStream = if endpoint.starts_with("udp://") {
        DynStream::new(open_udp(endpoint, timeout).map_err(map_session)?)
    } else {
        // Serial arm preserves USB-identity reconnect for USB-drop recovery.
        DynStream::new_serial(open_serial_with_timeout(endpoint, timeout).map_err(map_session)?)
    };
    let mut bus = PassthroughBus::from_session(PassthroughSession::with_timeout(stream, timeout));
    bus.enter()?;
    Ok(bus)
}

/// On WASM the caller supplies a WebSerial-backed stream through
/// [`PassthroughBus::from_stream`]; URL opening is handled by `bareConfig`.
#[cfg(target_arch = "wasm32")]
pub fn open_passthrough(endpoint: &str, _timeout: Duration) -> Result<PassthroughBus, HostError> {
    if endpoint.starts_with("serial://") || endpoint.starts_with("udp://") {
        Err(HostError(
            "passthrough endpoints must be supplied as a stream on wasm32".to_string(),
        ))
    } else {
        Err(HostError("no passthrough transport on wasm32".to_string()))
    }
}

/// Open a passthrough endpoint targeting a specific 7-bit downstream I2C address
/// (e.g. `0x20` or `0x21`).
pub fn open_passthrough_node(
    endpoint: &str,
    node: u8,
    timeout: Duration,
) -> Result<PassthroughBus, HostError> {
    Ok(open_passthrough(endpoint, timeout)?.with_node(node))
}

/// Request bootloader entry using a fresh passthrough connection.
pub fn request_bootloader(endpoint: &str, timeout: Duration) -> Result<(), HostError> {
    let mut bus = open_passthrough(endpoint, timeout)?;
    bus.enter_bootloader()
}

/// Request bootloader entry on a specific 7-bit downstream I2C node address.
pub fn request_bootloader_node(
    endpoint: &str,
    node: u8,
    timeout: Duration,
) -> Result<(), HostError> {
    let mut bus = open_passthrough_node(endpoint, node, timeout)?;
    bus.enter_bootloader()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bareboot_passthrough::{
        decode_frame, encode_frame, Frame, OP_EXIT, OP_RAW_READ, OP_RAW_WRITE, OP_PING,
    };
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::rc::Rc;

    /// Loopback bridge: answers session frames and emulates a Katapult node.
    struct LoopBridge {
        pending: VecDeque<Vec<u8>>,
        i2c_rx: VecDeque<u8>,
        raw_writes: Rc<RefCell<Vec<Vec<u8>>>>,
    }

    impl LoopBridge {
        fn new(raw_writes: Rc<RefCell<Vec<Vec<u8>>>>) -> Self {
            Self {
                pending: VecDeque::new(),
                i2c_rx: VecDeque::new(),
                raw_writes,
            }
        }

        fn reply(&mut self, opcode: u8, status: StatusCode, payload: &[u8]) {
            let mut bytes = [0u8; PT_MAX_PAYLOAD + 10];
            let len = encode_frame(
                &Frame::response(opcode, KATAPULT_BUS, KATAPULT_NODE, status, 0, payload),
                &mut bytes,
            )
            .unwrap();
            self.pending.push_back(bytes[..len].to_vec());
        }
    }

    impl Read for LoopBridge {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some(front) = self.pending.front_mut() else {
                return Ok(0);
            };
            let n = buf.len().min(front.len());
            buf[..n].copy_from_slice(&front[..n]);
            let rest = front.split_off(n);
            *front = rest;
            if self.pending.front().is_some_and(|f| f.is_empty()) {
                self.pending.pop_front();
            }
            Ok(n)
        }
    }

    impl Write for LoopBridge {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut bytes = [0u8; PT_MAX_PAYLOAD + 10];
            let len = encode_frame(&decode_frame(buf).unwrap(), &mut bytes).unwrap();
            let request = decode_frame(&bytes[..len]).unwrap();
            match request.opcode {
                bareboot_passthrough::OP_ENTER | OP_PING | OP_EXIT => {
                    self.reply(request.opcode, StatusCode::Ok, &[])
                }
                OP_RAW_WRITE => {
                    self.raw_writes.borrow_mut().push(request.payload.to_vec());
                    if request.payload.starts_with(&bareboot_protocol::HEADER) {
                        let mut katapult = [0u8; 64];
                        let reply_len = bareboot_protocol::encode_frame(
                            bareboot_protocol::responses::ACK,
                            &[0u8; 8],
                            &mut katapult,
                        )
                        .unwrap();
                        for byte in &katapult[..reply_len] {
                            self.i2c_rx.push_back(*byte);
                        }
                    }
                    self.reply(OP_RAW_WRITE, StatusCode::Ok, &[]);
                }
                OP_RAW_READ => {
                    let len = request.read_len() as usize;
                    let mut data = vec![0u8; len];
                    let mut n = 0;
                    while n < len {
                        let Some(byte) = self.i2c_rx.pop_front() else {
                            break;
                        };
                        data[n] = byte;
                        n += 1;
                    }
                    self.reply(OP_RAW_READ, StatusCode::Ok, &data[..n]);
                }
                _ => self.reply(request.opcode, StatusCode::UnsupportedOpcode, &[]),
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Loopback bridge behind a one-shot USB drop: while `failures_left > 0`
    /// every write fails with `BrokenPipe` (the bridge vanishing mid-exchange)
    /// without the frame ever reaching the bridge; the test arms it after
    /// `enter()` so the drop lands on the in-flight Katapult write.
    struct FlakyBridge {
        inner: LoopBridge,
        failures_left: Rc<Cell<u32>>,
    }

    impl Read for FlakyBridge {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl Write for FlakyBridge {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.failures_left.get() > 0 {
                self.failures_left
                    .set(self.failures_left.get() - 1);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "bridge USB drop",
                ));
            }
            self.inner.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    #[test]
    fn loopback_exchanges_katapult_frames() {
        let writes = Rc::new(RefCell::new(Vec::new()));
        let io = LoopBridge::new(writes.clone());
        let mut bus = PassthroughBus::from_stream(io, Duration::from_millis(50));
        bus.enter().unwrap();

        let mut request = [0u8; 64];
        let request_len = bareboot_protocol::encode_frame(
            bareboot_protocol::commands::CONNECT,
            &[0u8; 8],
            &mut request,
        )
        .unwrap();
        let response = bus
            .exchange(&request[..request_len], Duration::from_millis(50))
            .unwrap();

        let mut expected = [0u8; 64];
        let expected_len = bareboot_protocol::encode_frame(
            bareboot_protocol::responses::ACK,
            &[0u8; 8],
            &mut expected,
        )
        .unwrap();
        assert_eq!(response, expected[..expected_len]);
        assert_eq!(writes.borrow().len(), 1);
        assert_eq!(writes.borrow()[0], request[..request_len]);
    }

    #[test]
    fn usb_drop_mid_exchange_recovers_and_retries() {
        let writes = Rc::new(RefCell::new(Vec::new()));
        let failures_left = Rc::new(Cell::new(0u32));
        let io = FlakyBridge {
            inner: LoopBridge::new(writes.clone()),
            failures_left: failures_left.clone(),
        };
        let mut bus = PassthroughBus::from_stream(io, Duration::from_millis(50));
        bus.enter().unwrap();
        // Bridge USB drops on the next write (the in-flight Katapult frame).
        failures_left.set(1);

        let mut request = [0u8; 64];
        let request_len = bareboot_protocol::encode_frame(
            bareboot_protocol::commands::CONNECT,
            &[0u8; 8],
            &mut request,
        )
        .unwrap();
        let response = bus
            .exchange(&request[..request_len], Duration::from_millis(500))
            .unwrap();

        let mut expected = [0u8; 64];
        let expected_len = bareboot_protocol::encode_frame(
            bareboot_protocol::responses::ACK,
            &[0u8; 8],
            &mut expected,
        )
        .unwrap();
        assert_eq!(response, expected[..expected_len]);
        assert_eq!(failures_left.get(), 0, "the single dropped write was consumed");
        // The dropped attempt never reached the bridge: exactly one raw write
        // (the post-reconnect retry) was delivered.
        assert_eq!(writes.borrow().len(), 1);
        assert_eq!(writes.borrow()[0], request[..request_len]);
    }

    #[test]
    fn bootloader_strobe_is_a_single_raw_byte() {
        let writes = Rc::new(RefCell::new(Vec::new()));
        let io = LoopBridge::new(writes.clone());
        let mut bus = PassthroughBus::from_stream(io, Duration::from_millis(50));
        bus.enter_bootloader().unwrap();
        assert_eq!(
            writes.borrow().as_slice(),
            &[vec![ENTER_BOOTLOADER_STROBE]]
        );
    }
}
