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
    crc32_ieee, DynStream, PassthroughSession, SessionError, StatusCode, Stream, PT_MAX_PAYLOAD,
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
    bus_id: u8,
    node: u8,
}

impl fmt::Debug for PassthroughBus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PassthroughBus")
            .field("entered", &self.session.is_entered())
            .field("timeout", &self.session.timeout())
            .field("bus_id", &self.bus_id)
            .field("node", &self.node)
            .finish()
    }
}

impl PassthroughBus {
    /// Wrap a session that is already negotiating with a bridge.
    pub fn from_session(session: PassthroughSession<DynStream>) -> Self {
        Self {
            session,
            bus_id: KATAPULT_BUS,
            node: KATAPULT_NODE,
        }
    }

    /// Override the downstream passthrough bus ID (default: [`KATAPULT_BUS`] `0x00`).
    pub fn with_bus(mut self, bus_id: u8) -> Self {
        self.bus_id = bus_id;
        self
    }

    /// Returns the downstream passthrough bus ID targeted by this bus.
    pub fn bus_id(&self) -> u8 {
        self.bus_id
    }

    /// Updates the downstream passthrough bus ID targeted by this bus.
    pub fn set_bus_id(&mut self, bus_id: u8) {
        self.bus_id = bus_id;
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
            match self.session.raw_write(self.bus_id, self.node, bytes) {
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
            match self.session.raw_read(self.bus_id, self.node, len, out) {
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
            | SessionError::Timeout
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

/// Open a raw passthrough session (without automatically sending `OP_ENTER`).
#[cfg(not(target_arch = "wasm32"))]
pub fn open_passthrough_session(
    endpoint: &str,
    timeout: Duration,
) -> Result<PassthroughSession<DynStream>, HostError> {
    use bareboot_passthrough::serial::open_serial_with_timeout;
    use bareboot_passthrough::udp::open_udp;

    let stream: DynStream = if endpoint.starts_with("udp://") {
        DynStream::new(open_udp(endpoint, timeout).map_err(map_session)?)
    } else {
        DynStream::new_serial(open_serial_with_timeout(endpoint, timeout).map_err(map_session)?)
    };
    Ok(PassthroughSession::with_timeout(stream, timeout))
}

/// Perform a safety-gated host board OTA self-update over `session` (`OP_OTA_*`).
///
/// Computes IEEE 802.3 CRC-32 over `image`, queries `ota_max_chunk` via `get_info`,
/// streams idempotent chunks with `OP_OTA_WRITE`, verifies/commits via `OP_OTA_COMMIT`,
/// and issues `OP_OTA_REBOOT`.
pub fn run_host_ota<IO: std::io::Read + std::io::Write>(
    session: &mut PassthroughSession<IO>,
    image: &[u8],
    target_slot: u8,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<(), HostError> {
    if image.is_empty() {
        return Err(HostError("host OTA image must not be empty".to_string()));
    }
    let crc32 = crc32_ieee(image);
    let max_frame_chunk = PT_MAX_PAYLOAD.saturating_sub(4);
    let advertised = session
        .get_info()
        .map(|info| info.ota_max_chunk as usize)
        .unwrap_or(0);
    let chunk_size = if advertised > 0 {
        advertised.min(max_frame_chunk)
    } else {
        max_frame_chunk
    };

    session
        .ota_begin(image.len() as u32, crc32, target_slot)
        .map_err(|e| HostError(format!("host OTA begin failed: {e}")))?;

    let mut offset = 0usize;
    while offset < image.len() {
        let end = (offset + chunk_size).min(image.len());
        session
            .ota_write(offset as u32, &image[offset..end])
            .map_err(|e| HostError(format!("host OTA write failed at offset {offset}: {e}")))?;
        offset = end;
        on_progress(offset, image.len());
    }

    session
        .ota_commit(crc32)
        .map_err(|e| HostError(format!("host OTA commit failed: {e}")))?;
    session
        .ota_reboot()
        .map_err(|e| HostError(format!("host OTA reboot failed: {e}")))?;
    Ok(())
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
        bus_id: u8,
        pending: VecDeque<Vec<u8>>,
        i2c_rx: VecDeque<u8>,
        raw_writes: Rc<RefCell<Vec<Vec<u8>>>>,
        seen_buses: Rc<RefCell<Vec<u8>>>,
    }

    impl LoopBridge {
        fn new(raw_writes: Rc<RefCell<Vec<Vec<u8>>>>) -> Self {
            Self::with_bus(KATAPULT_BUS, raw_writes, Rc::new(RefCell::new(Vec::new())))
        }

        fn with_bus(
            bus_id: u8,
            raw_writes: Rc<RefCell<Vec<Vec<u8>>>>,
            seen_buses: Rc<RefCell<Vec<u8>>>,
        ) -> Self {
            Self {
                bus_id,
                pending: VecDeque::new(),
                i2c_rx: VecDeque::new(),
                raw_writes,
                seen_buses,
            }
        }

        fn reply(&mut self, opcode: u8, status: StatusCode, payload: &[u8]) {
            let mut bytes = [0u8; bareboot_passthrough::MAX_FRAME_LEN];
            let len = encode_frame(
                &Frame::response(opcode, self.bus_id, KATAPULT_NODE, status, 0, payload),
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
            let mut bytes = [0u8; bareboot_passthrough::MAX_FRAME_LEN];
            let len = encode_frame(&decode_frame(buf).unwrap(), &mut bytes).unwrap();
            let request = decode_frame(&bytes[..len]).unwrap();
            match request.opcode {
                bareboot_passthrough::OP_ENTER | OP_PING | OP_EXIT => {
                    self.reply(request.opcode, StatusCode::Ok, &[])
                }
                OP_RAW_WRITE => {
                    self.seen_buses.borrow_mut().push(request.bus);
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
                    self.seen_buses.borrow_mut().push(request.bus);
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

    #[test]
    fn non_zero_bus_id_is_routed_in_raw_write_and_read() {
        let uart0 = bareboot_passthrough::BUS_UART_BASE; // 0x10
        let writes = Rc::new(RefCell::new(Vec::new()));
        let seen_buses = Rc::new(RefCell::new(Vec::new()));
        let io = LoopBridge::with_bus(uart0, writes.clone(), seen_buses.clone());
        let mut bus = PassthroughBus::from_stream(io, Duration::from_millis(50)).with_bus(uart0);
        assert_eq!(bus.bus_id(), uart0);
        bus.enter().unwrap();

        let mut request = [0u8; 64];
        let request_len = bareboot_protocol::encode_frame(
            bareboot_protocol::commands::CONNECT,
            &[0u8; 8],
            &mut request,
        )
        .unwrap();
        let _ = bus
            .exchange(&request[..request_len], Duration::from_millis(50))
            .unwrap();
        assert_eq!(seen_buses.borrow().as_slice(), &[uart0, uart0]);

        bus.set_bus_id(0x11);
        assert_eq!(bus.bus_id(), 0x11);
    }

    #[test]
    fn run_host_ota_streams_verifies_and_reboots() {
        use bareboot_passthrough::{
            DeviceInfo, OP_GET_INFO, OP_OTA_BEGIN, OP_OTA_COMMIT, OP_OTA_REBOOT, OP_OTA_WRITE,
            PROTOCOL_VERSION,
        };

        struct MockOtaBridge {
            pending: VecDeque<Vec<u8>>,
            staged: Vec<u8>,
            expected_crc: u32,
            target_slot: u8,
            committed: bool,
            rebooted: bool,
        }

        impl MockOtaBridge {
            fn reply(&mut self, opcode: u8, status: StatusCode, payload: &[u8]) {
                let mut buf = [0u8; bareboot_passthrough::MAX_FRAME_LEN];
                let len = encode_frame(
                    &Frame::response(opcode, 0, 0, status, 0, payload),
                    &mut buf,
                )
                .unwrap();
                self.pending.push_back(buf[..len].to_vec());
            }
        }

        impl Read for MockOtaBridge {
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

        impl Write for MockOtaBridge {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let req = decode_frame(buf).unwrap();
                match req.opcode {
                    OP_GET_INFO => {
                        let info = DeviceInfo {
                            protocol_version: PROTOCOL_VERSION,
                            supported_buses: bareboot_passthrough::BUS_CAP_HOST_OTA,
                            max_payload: PT_MAX_PAYLOAD as u16,
                            firmware_version: 0x0002_0000,
                            ota_max_chunk: 256,
                            bus_count: 0,
                        };
                        let mut p = [0u8; bareboot_passthrough::DEVICE_INFO_LEN];
                        info.encode(&mut p).unwrap();
                        self.reply(OP_GET_INFO, StatusCode::Ok, &p);
                    }
                    OP_OTA_BEGIN => {
                        let total = u32::from_le_bytes(req.payload[0..4].try_into().unwrap());
                        self.expected_crc =
                            u32::from_le_bytes(req.payload[4..8].try_into().unwrap());
                        self.target_slot = req.payload[8];
                        self.staged = vec![0u8; total as usize];
                        self.reply(OP_OTA_BEGIN, StatusCode::Ok, &[]);
                    }
                    OP_OTA_WRITE => {
                        let offset =
                            u32::from_le_bytes(req.payload[0..4].try_into().unwrap()) as usize;
                        let chunk = &req.payload[4..];
                        self.staged[offset..offset + chunk.len()].copy_from_slice(chunk);
                        self.reply(OP_OTA_WRITE, StatusCode::Ok, &[]);
                    }
                    OP_OTA_COMMIT => {
                        let crc = u32::from_le_bytes(req.payload[0..4].try_into().unwrap());
                        if crc == self.expected_crc && crc32_ieee(&self.staged) == crc {
                            self.committed = true;
                            self.reply(OP_OTA_COMMIT, StatusCode::Ok, &[]);
                        } else {
                            self.reply(OP_OTA_COMMIT, StatusCode::InvalidCrc, &[]);
                        }
                    }
                    OP_OTA_REBOOT => {
                        self.rebooted = true;
                        self.reply(OP_OTA_REBOOT, StatusCode::Ok, &[]);
                    }
                    _ => self.reply(req.opcode, StatusCode::UnsupportedOpcode, &[]),
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let image: Vec<u8> = (0..700).map(|i| (i * 37) as u8).collect();
        let bridge = MockOtaBridge {
            pending: VecDeque::new(),
            staged: Vec::new(),
            expected_crc: 0,
            target_slot: 0,
            committed: false,
            rebooted: false,
        };
        let mut session = PassthroughSession::with_timeout(bridge, Duration::from_millis(50));
        let mut progress = Vec::new();
        run_host_ota(&mut session, &image, 1, |done, total| {
            progress.push((done, total));
        })
        .unwrap();
        let b = session.into_inner();
        assert_eq!(b.staged, image);
        assert_eq!(b.target_slot, 1);
        assert!(b.committed);
        assert!(b.rebooted);
        assert_eq!(progress, vec![(256, 700), (512, 700), (700, 700)]);
    }

    /// Loopback bridge that drops the first `drop_replies` passthrough replies
    /// (causing `SessionError::Timeout` on the host) before replying normally.
    struct TimeoutBridge {
        inner: LoopBridge,
        drop_replies: Rc<Cell<u32>>,
    }

    impl Read for TimeoutBridge {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl Write for TimeoutBridge {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let before = self.inner.pending.len();
            let written = self.inner.write(buf)?;
            if self.drop_replies.get() > 0 && self.inner.pending.len() > before {
                self.inner.pending.pop_back();
                self.drop_replies.set(self.drop_replies.get() - 1);
            }
            Ok(written)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    #[test]
    fn timeout_mid_exchange_retries_and_succeeds() {
        let writes = Rc::new(RefCell::new(Vec::new()));
        let drop_replies = Rc::new(Cell::new(0u32));
        let io = TimeoutBridge {
            inner: LoopBridge::new(writes.clone()),
            drop_replies: drop_replies.clone(),
        };
        let mut bus = PassthroughBus::from_stream(io, Duration::from_millis(20));
        bus.enter().unwrap();

        // Drop the reply to the first OP_RAW_WRITE so the session returns
        // `SessionError::Timeout`; outer exchange deadline permits a retry.
        drop_replies.set(1);

        let mut request = [0u8; 64];
        let request_len = bareboot_protocol::encode_frame(
            bareboot_protocol::commands::CONNECT,
            &[0u8; 8],
            &mut request,
        )
        .unwrap();
        let response = bus
            .exchange(&request[..request_len], Duration::from_millis(300))
            .unwrap();

        let mut expected = [0u8; 64];
        let expected_len = bareboot_protocol::encode_frame(
            bareboot_protocol::responses::ACK,
            &[0u8; 8],
            &mut expected,
        )
        .unwrap();
        assert_eq!(response, expected[..expected_len]);
        assert_eq!(drop_replies.get(), 0, "the dropped reply was consumed");
        assert_eq!(writes.borrow().len(), 2, "retried raw write after timeout");
    }

    #[test]
    fn timeout_past_deadline_returns_error() {
        let writes = Rc::new(RefCell::new(Vec::new()));
        let drop_replies = Rc::new(Cell::new(0u32));
        let io = TimeoutBridge {
            inner: LoopBridge::new(writes.clone()),
            drop_replies: drop_replies.clone(),
        };
        let mut bus = PassthroughBus::from_stream(io, Duration::from_millis(20));
        bus.enter().unwrap();

        // Drop more replies than the outer exchange deadline can wait out.
        drop_replies.set(50);

        let mut request = [0u8; 64];
        let request_len = bareboot_protocol::encode_frame(
            bareboot_protocol::commands::CONNECT,
            &[0u8; 8],
            &mut request,
        )
        .unwrap();
        let err = bus
            .exchange(&request[..request_len], Duration::from_millis(35))
            .unwrap_err();
        assert!(
            err.to_string().contains("passthrough response timeout"),
            "unexpected error: {err}"
        );
    }
}
