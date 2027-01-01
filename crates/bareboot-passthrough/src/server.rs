//! Safety-gated passthrough server (protocol v1.1).
//!
//! ```text
//! NORMAL --OP_ENTER(disarmed)--> PASSTHROUGH --OP_EXIT / watchdog / link loss--> NORMAL
//! ```
//!
//! Any valid command refreshes a sliding-window watchdog; there is no need to
//! re-send `OP_ENTER` before each transaction. Expiry emits a clean
//! `RESP_EXIT` carrying [`StatusCode::SessionExpired`], broadcasts a disarm,
//! restores normal bus roles, and rejects later frames with
//! `NotInPassthrough`. A malformed frame only rejects that individual frame.
//!
//! The server is generic over blocking `embedded_io` streams, so native USB
//! CDC, USART CDC, RTT and UDP bridges all produce identical responses.

use embedded_io::{Error as IoError, ErrorKind as IoErrorKind, Read as IoRead, Write as IoWrite};

use crate::buses::BusAccess;
use crate::codec::{
    bus_kind, decode_frame, encode_device_manifest, encode_frame, response_opcode, BusDescriptor,
    BusKind, BusMode, DeviceInfo, Frame, FrameError, StatusCode, BUS_CAP_LOCAL, BUS_LOCAL,
    DEFAULT_WATCHDOG_MS, LOCAL_REG_WATCHDOG_TIMEOUT_MS, MAX_BUS_DESCRIPTORS, MAX_FRAME_LEN,
    OP_DISCOVER, OP_EMERGENCY_STOP, OP_ENTER, OP_EXIT, OP_GET_INFO, OP_KEEPALIVE, OP_OTA_BEGIN,
    OP_OTA_COMMIT, OP_OTA_REBOOT, OP_OTA_WRITE, OP_PING, OP_RAW_READ, OP_RAW_WRITE, OP_READ,
    OP_SCAN_BUS, OP_SET_BUS_CONFIG, OP_SYNC_WRITE, OP_WRITE, PROTOCOL_VERSION, PT_HEADER_LEN,
    PT_MAX_PAYLOAD, PT_OVERHEAD, PT_SYNC, SCAN_MASK_LEN,
};
use crate::framer::PassthroughFramer;

/// Reduce a bus result to the wire status code (success becomes `Ok`).
fn status_of(result: Result<(), StatusCode>) -> StatusCode {
    match result {
        Ok(()) => StatusCode::Ok,
        Err(status) => status,
    }
}

/// Passthrough safety state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Normal flight-control operation; only `PING`/`GET_INFO`/`ENTER` accepted.
    Normal,
    /// Passthrough owns all bus I/O; register and raw frames are forwarded.
    Passthrough,
}

/// Errors surfaced by the device server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerError {
    /// Underlying byte-stream I/O error kind.
    Io(IoErrorKind),
    /// The link closed while reading a frame (treated as link loss).
    UnexpectedEof,
    /// Frame codec rejection.
    Frame(FrameError),
    /// Caller-provided response buffer is too small.
    BufferTooSmall,
}

fn map_exact_error<E: IoError>(error: embedded_io::ReadExactError<E>) -> ServerError {
    match error {
        embedded_io::ReadExactError::Other(err) => ServerError::Io(err.kind()),
        embedded_io::ReadExactError::UnexpectedEof => ServerError::UnexpectedEof,
    }
}

/// Device-side passthrough server, generic over a blocking byte stream and a
/// bus owner.
pub struct PassthroughServer<R, W, B> {
    reader: R,
    writer: W,
    buses: B,
    mode: Mode,
    watchdog_ms: u16,
    last_activity_ms: u32,
    /// Incremental, resynchronising decoder for the non-blocking read path.
    framer: PassthroughFramer,
}

impl<R, W, B> PassthroughServer<R, W, B> {
    /// Construct a server in [`Mode::Normal`] with the default watchdog.
    pub const fn new(reader: R, writer: W, buses: B) -> Self {
        Self {
            reader,
            writer,
            buses,
            mode: Mode::Normal,
            watchdog_ms: DEFAULT_WATCHDOG_MS,
            last_activity_ms: 0,
            framer: PassthroughFramer::new(),
        }
    }

    /// Override the watchdog timeout (milliseconds).
    pub fn with_watchdog_ms(mut self, ms: u16) -> Self {
        self.watchdog_ms = if ms == 0 { DEFAULT_WATCHDOG_MS } else { ms };
        self
    }

    /// Current safety state.
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// True while passthrough owns the buses.
    pub const fn is_active(&self) -> bool {
        matches!(self.mode, Mode::Passthrough)
    }

    /// Configured watchdog timeout in milliseconds.
    pub const fn watchdog_ms(&self) -> u16 {
        self.watchdog_ms
    }

    /// Set the watchdog timeout in milliseconds.
    pub fn set_watchdog_ms(&mut self, ms: u16) {
        self.watchdog_ms = if ms == 0 { DEFAULT_WATCHDOG_MS } else { ms };
    }

    /// Borrow the bus owner.
    pub const fn buses(&self) -> &B {
        &self.buses
    }

    /// Mutably borrow the bus owner (application telemetry publication).
    pub fn buses_mut(&mut self) -> &mut B {
        &mut self.buses
    }

    /// Borrow the stream halves.
    pub const fn streams(&self) -> (&R, &W) {
        (&self.reader, &self.writer)
    }

    /// Consume the server and return its parts.
    pub fn into_parts(self) -> (R, W, B) {
        (self.reader, self.writer, self.buses)
    }

    /// Leave passthrough, broadcast a disarm and restore normal bus roles.
    fn exit(&mut self) -> StatusCode
    where
        B: BusAccess,
    {
        let status = status_of(self.buses.broadcast_disarm());
        self.mode = Mode::Normal;
        self.buses.set_passthrough_active(false);
        self.framer.reset();
        status
    }

    /// Force an immediate safety exit (used for link loss and faults).
    pub fn force_exit(&mut self) -> StatusCode
    where
        B: BusAccess,
    {
        self.exit()
    }

    fn write_response(
        &self,
        out: &mut [u8],
        opcode: u8,
        status: StatusCode,
        payload: &[u8],
    ) -> Result<usize, ServerError> {
        encode_frame(
            &Frame::response(opcode, BUS_LOCAL, 0, status, 0, payload),
            out,
        )
        .map_err(|e| match e {
            FrameError::BufferTooSmall => ServerError::BufferTooSmall,
            other => ServerError::Frame(other),
        })
    }

    fn expired(&self, now_ms: u32) -> bool {
        self.is_active()
            && now_ms.wrapping_sub(self.last_activity_ms) >= self.watchdog_ms as u32
    }

    /// Handle one already-framed request without touching the stream.
    ///
    /// Any valid command (including `PING`, `GET_INFO` and both raw opcodes)
    /// refreshes the watchdog; malformed frames never do. Watchdog expiry is
    /// detected here as well as by [`Self::poll`], so a delayed request after
    /// expiry is answered with `RESP_EXIT`/`SessionExpired` and no bus I/O.
    pub fn handle_frame(
        &mut self,
        bytes: &[u8],
        now_ms: u32,
        out: &mut [u8],
    ) -> Result<usize, ServerError>
    where
        B: BusAccess,
    {
        // Check the safety timer before decoding: a malformed frame must not
        // keep an already-expired session alive.
        if self.expired(now_ms) {
            let _ = self.exit();
            return self.write_response(out, OP_EXIT, StatusCode::SessionExpired, &[]);
        }

        let echoed_opcode = bytes.get(2).copied().unwrap_or(0);
        let frame = match decode_frame(bytes) {
            Ok(frame) => frame,
            Err(error) => {
                return self.write_response(
                    out,
                    response_opcode(echoed_opcode),
                    error.status(),
                    &[],
                );
            }
        };

        if self.mode == Mode::Normal && requires_passthrough(frame.opcode) {
            return self.write_response(
                out,
                response_opcode(frame.opcode),
                StatusCode::NotInPassthrough,
                &[],
            );
        }

        // v1.1 sliding window: every valid frame refreshes the timer, without
        // requiring an intervening OP_ENTER.
        self.last_activity_ms = now_ms;
        let mut payload = [0u8; PT_MAX_PAYLOAD];
        let (status, len) = self.dispatch(&frame, now_ms, &mut payload);
        self.write_response(out, frame.opcode, status, &payload[..len])
    }

    fn dispatch(
        &mut self,
        frame: &Frame<'_>,
        now_ms: u32,
        payload: &mut [u8; PT_MAX_PAYLOAD],
    ) -> (StatusCode, usize)
    where
        B: BusAccess,
    {
        match frame.opcode {
            OP_PING | OP_KEEPALIVE => (StatusCode::Ok, 0),
            OP_ENTER => {
                if !self.buses.all_disarmed() {
                    return (StatusCode::NotDisarmed, 0);
                }
                let status = status_of(self.buses.broadcast_disarm());
                if status == StatusCode::Ok {
                    self.mode = Mode::Passthrough;
                    self.buses.set_passthrough_active(true);
                    self.last_activity_ms = now_ms;
                    self.framer.reset();
                }
                (status, 0)
            }
            OP_EXIT | OP_EMERGENCY_STOP => (self.exit(), 0),
            OP_GET_INFO | OP_DISCOVER => {
                let mut descriptors = [BusDescriptor {
                    bus_id: 0,
                    mode: BusMode::I2c,
                    default_baud: 0,
                    flags: 0,
                }; MAX_BUS_DESCRIPTORS];
                let bus_count = self
                    .buses
                    .bus_descriptors(&mut descriptors)
                    .min(MAX_BUS_DESCRIPTORS);
                let info = DeviceInfo {
                    protocol_version: PROTOCOL_VERSION,
                    supported_buses: self.buses.supported_buses() | BUS_CAP_LOCAL,
                    max_payload: PT_MAX_PAYLOAD as u16,
                    firmware_version: self.buses.firmware_version(),
                    ota_max_chunk: self.buses.ota_max_chunk(),
                    bus_count: bus_count as u8,
                };
                match encode_device_manifest(&info, &descriptors[..bus_count], payload) {
                    Ok(len) => (StatusCode::Ok, len),
                    Err(_) => (StatusCode::ExecutionFault, 0),
                }
            }
            OP_SET_BUS_CONFIG => {
                if frame.payload.len() < 6 {
                    return (StatusCode::InvalidLength, 0);
                }
                let baud = u32::from_le_bytes([
                    frame.payload[0],
                    frame.payload[1],
                    frame.payload[2],
                    frame.payload[3],
                ]);
                let timeout_ms = u16::from_le_bytes([frame.payload[4], frame.payload[5]]);
                (
                    status_of(self.buses.configure_bus(frame.bus, baud, timeout_ms)),
                    0,
                )
            }
            OP_OTA_BEGIN => {
                if !self.buses.all_disarmed() {
                    return (StatusCode::NotDisarmed, 0);
                }
                if frame.payload.len() < 9 {
                    return (StatusCode::InvalidLength, 0);
                }
                let total_size = u32::from_le_bytes([
                    frame.payload[0],
                    frame.payload[1],
                    frame.payload[2],
                    frame.payload[3],
                ]);
                let crc32 = u32::from_le_bytes([
                    frame.payload[4],
                    frame.payload[5],
                    frame.payload[6],
                    frame.payload[7],
                ]);
                let target_slot = frame.payload[8];
                (
                    status_of(self.buses.ota_begin(total_size, crc32, target_slot)),
                    0,
                )
            }
            OP_OTA_WRITE => {
                if frame.payload.len() < 4 {
                    return (StatusCode::InvalidLength, 0);
                }
                let offset = u32::from_le_bytes([
                    frame.payload[0],
                    frame.payload[1],
                    frame.payload[2],
                    frame.payload[3],
                ]);
                (
                    status_of(self.buses.ota_write(offset, &frame.payload[4..])),
                    0,
                )
            }
            OP_OTA_COMMIT => {
                if frame.payload.len() < 4 {
                    return (StatusCode::InvalidLength, 0);
                }
                let crc32 = u32::from_le_bytes([
                    frame.payload[0],
                    frame.payload[1],
                    frame.payload[2],
                    frame.payload[3],
                ]);
                (status_of(self.buses.ota_commit(crc32)), 0)
            }
            OP_OTA_REBOOT => {
                if !self.buses.all_disarmed() {
                    return (StatusCode::NotDisarmed, 0);
                }
                (status_of(self.buses.ota_reboot()), 0)
            }
            OP_READ => {
                let len = frame.payload.len();
                if len == 0 || len > PT_MAX_PAYLOAD {
                    return (StatusCode::InvalidLength, 0);
                }
                let status = status_of(self.buses.read(
                    frame.bus,
                    frame.node,
                    frame.register(),
                    &mut payload[..len],
                ));
                (status, if status == StatusCode::Ok { len } else { 0 })
            }
            OP_WRITE => {
                let status = status_of(self.buses.write(
                    frame.bus,
                    frame.node,
                    frame.register(),
                    frame.payload,
                ));
                if status == StatusCode::Ok
                    && frame.bus == BUS_LOCAL
                    && frame.register() == LOCAL_REG_WATCHDOG_TIMEOUT_MS
                    && frame.payload.len() >= 2
                {
                    self.set_watchdog_ms(u16::from_le_bytes([
                        frame.payload[0],
                        frame.payload[1],
                    ]));
                }
                (status, 0)
            }
            OP_SYNC_WRITE => (
                status_of(self.buses.send_packet(frame.bus, frame.payload)),
                0,
            ),
            OP_RAW_WRITE => (
                status_of(self.buses.raw_write(frame.bus, frame.node, frame.payload)),
                0,
            ),
            OP_RAW_READ => {
                let len = frame.read_len() as usize;
                if len == 0 || len > PT_MAX_PAYLOAD {
                    return (StatusCode::InvalidLength, 0);
                }
                match self.buses.raw_read(frame.bus, frame.node, &mut payload[..len]) {
                    Ok(read) => (StatusCode::Ok, read.min(PT_MAX_PAYLOAD)),
                    Err(status) => (status, 0),
                }
            }
            OP_SCAN_BUS => {
                if bus_kind(frame.bus) != BusKind::I2c {
                    return (StatusCode::InvalidBus, 0);
                }
                let mut mask = [0u8; SCAN_MASK_LEN];
                let status = status_of(self.buses.scan_i2c(frame.bus, &mut mask));
                if status != StatusCode::Ok {
                    return (status, 0);
                }
                payload[..SCAN_MASK_LEN].copy_from_slice(&mask);
                (StatusCode::Ok, SCAN_MASK_LEN)
            }
            _ => (StatusCode::UnsupportedOpcode, 0),
        }
    }

    /// Check the watchdog and emit an `OP_EXIT` response with
    /// [`StatusCode::SessionExpired`] when it expired.
    pub fn poll(&mut self, now_ms: u32, out: &mut [u8]) -> Result<Option<usize>, ServerError>
    where
        B: BusAccess,
    {
        if self.expired(now_ms) {
            let _ = self.exit();
            return self
                .write_response(out, OP_EXIT, StatusCode::SessionExpired, & [])
                .map(Some);
        }
        Ok(None)
    }

    fn read_frame(&mut self, buf: &mut [u8; MAX_FRAME_LEN]) -> Result<usize, ServerError>
    where
        R: IoRead,
    {
        // Resynchronise on the sync byte so a stray CDC byte cannot wedge the
        // link; the CRC still rejects any resulting malformed frame.
        loop {
            let mut sync = [0u8; 1];
            self.reader
                .read_exact(&mut sync)
                .map_err(map_exact_error)?;
            if sync[0] == PT_SYNC {
                buf[0] = sync[0];
                break;
            }
        }
        self.reader
            .read_exact(&mut buf[1..PT_HEADER_LEN])
            .map_err(map_exact_error)?;
        let len = u16::from_le_bytes([buf[7], buf[8]]) as usize;
        if len > PT_MAX_PAYLOAD {
            return Err(ServerError::Frame(FrameError::PayloadTooLarge));
        }
        let total = PT_OVERHEAD + len;
        self.reader
            .read_exact(&mut buf[PT_HEADER_LEN..total])
            .map_err(map_exact_error)?;
        Ok(total)
    }

    /// Service at most one frame with a **blocking** read.
    ///
    /// Returns `true` when a request frame was handled. A closed or failing
    /// link triggers the same safety exit as a watchdog expiry. Callers that
    /// must never block on the read path should use [`Self::service_once`].
    pub fn service(&mut self, now_ms: u32) -> Result<bool, ServerError>
    where
        R: IoRead,
        W: IoWrite,
        B: BusAccess,
    {
        let mut out = [0u8; MAX_FRAME_LEN];
        if let Some(len) = self.poll(now_ms, &mut out)? {
            self.writer
                .write_all(&out[..len])
                .map_err(|e| ServerError::Io(e.kind()))?;
        }

        let mut frame_bytes = [0u8; MAX_FRAME_LEN];
        let len = match self.read_frame(&mut frame_bytes) {
            Ok(len) => len,
            Err(ServerError::UnexpectedEof) | Err(ServerError::Io(_)) => {
                let _ = self.exit();
                return Ok(false);
            }
            // The header is valid enough to echo an opcode; `handle_frame`
            // rejects the oversized length with `InvalidLength`.
            Err(ServerError::Frame(_)) => PT_HEADER_LEN,
            Err(other) => return Err(other),
        };
        let response_len = self.handle_frame(&frame_bytes[..len], now_ms, &mut out)?;
        self.writer
            .write_all(&out[..response_len])
            .map_err(|e| ServerError::Io(e.kind()))?;
        Ok(true)
    }

    /// Service without ever blocking for a full frame: perform **one**
    /// `read()` and drain any complete frames the framer finds in it.
    ///
    /// A short read, several frames in one datagram, and CRC/noise resync are
    /// all handled without delaying the watchdog check. Returns the number
    /// of request frames handled. `UnexpectedEof` means link loss (the server
    /// has already exited when that error is returned).
    pub fn service_once(&mut self, now_ms: u32) -> Result<usize, ServerError>
    where
        R: IoRead,
        W: IoWrite,
        B: BusAccess,
    {
        let mut out = [0u8; MAX_FRAME_LEN];
        if let Some(len) = self.poll(now_ms, &mut out)? {
            self.writer
                .write_all(&out[..len])
                .map_err(|e| ServerError::Io(e.kind()))?;
        }

        let mut chunk = [0u8; MAX_FRAME_LEN];
        let read = match self.reader.read(&mut chunk) {
            Ok(n) => n,
            Err(error) => {
                let _ = self.exit();
                return Err(ServerError::Io(error.kind()));
            }
        };
        if read == 0 {
            let _ = self.exit();
            return Err(ServerError::UnexpectedEof);
        }

        // Take the framer out so the closure can borrow the rest of `self`.
        let mut framer = core::mem::replace(&mut self.framer, PassthroughFramer::new());
        let mut handled = 0usize;
        let mut first_error: Option<ServerError> = None;
        framer.push_bytes(&chunk[..read], |frame| {
            if first_error.is_some() {
                return;
            }
            match self.handle_frame(frame, now_ms, &mut out) {
                Ok(len) => match self.writer.write_all(&out[..len]) {
                    Ok(()) => handled += 1,
                    Err(error) => first_error = Some(ServerError::Io(error.kind())),
                },
                Err(error) => first_error = Some(error),
            }
        });
        self.framer = framer;
        match first_error {
            Some(error) => Err(error),
            None => Ok(handled),
        }
    }
}

/// Opcodes that may only be processed while passthrough is active.
pub fn requires_passthrough(opcode: u8) -> bool {
    matches!(
        opcode,
        OP_EXIT
            | OP_READ
            | OP_WRITE
            | OP_SYNC_WRITE
            | OP_RAW_WRITE
            | OP_RAW_READ
            | OP_SET_BUS_CONFIG
            | OP_SCAN_BUS
            | OP_KEEPALIVE
            | OP_EMERGENCY_STOP
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buses::LocalControlTable;
    use crate::codec::{
        BUS_BROADCAST_ALL, LOCAL_REG_MODE_STATE, RESP_EXIT, RESP_RAW_WRITE,
    };
    // Broadcast node address; the crate intentionally has no register deps.
    const NODE_ALL: u8 = 0xFF;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct TestIoError;

    impl IoError for TestIoError {
        fn kind(&self) -> IoErrorKind {
            IoErrorKind::Other
        }
    }

    /// In-memory `embedded_io` stream with independently sized buffers.
    struct TestStream<const N: usize> {
        rx: [u8; N],
        rx_len: usize,
        rx_pos: usize,
        tx: [u8; N],
        tx_len: usize,
    }

    impl<const N: usize> TestStream<N> {
        fn new(rx: &[u8]) -> Self {
            assert!(rx.len() <= N);
            let mut stream = Self {
                rx: [0; N],
                rx_len: rx.len(),
                rx_pos: 0,
                tx: [0; N],
                tx_len: 0,
            };
            stream.rx[..rx.len()].copy_from_slice(rx);
            stream
        }
    }

    impl<const N: usize> embedded_io::ErrorType for TestStream<N> {
        type Error = TestIoError;
    }

    impl<const N: usize> IoWrite for TestStream<N> {
        fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            let n = buf.len().min(self.tx.len() - self.tx_len);
            self.tx[self.tx_len..self.tx_len + n].copy_from_slice(&buf[..n]);
            self.tx_len += n;
            Ok(n)
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl<const N: usize> IoRead for TestStream<N> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let remaining = self.rx_len - self.rx_pos;
            let n = buf.len().min(remaining);
            buf[..n].copy_from_slice(&self.rx[self.rx_pos..self.rx_pos + n]);
            self.rx_pos += n;
            Ok(n)
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Record {
        bus: u8,
        node: u8,
        reg: u16,
        payload: [u8; 8],
        len: usize,
        raw: bool,
    }

    #[derive(Debug)]
    struct MockBus {
        armed: bool,
        disarms: usize,
        active: bool,
        local: LocalControlTable,
        scan_mask: [u8; SCAN_MASK_LEN],
        records: [Record; 12],
        record_len: usize,
        raw_read_data: [u8; 8],
    }

    impl MockBus {
        fn new() -> Self {
            Self {
                armed: false,
                disarms: 0,
                active: false,
                local: LocalControlTable::new(0x0002_0007, 0x0B),
                scan_mask: [0; SCAN_MASK_LEN],
                records: [Record {
                    bus: 0,
                    node: 0,
                    reg: 0,
                    payload: [0; 8],
                    len: 0,
                    raw: false,
                }; 12],
                record_len: 0,
                raw_read_data: [0x5A; 8],
            }
        }

        fn record(&mut self, bus: u8, node: u8, reg: u16, bytes: &[u8], raw: bool) {
            if self.record_len >= self.records.len() {
                return;
            }
            let mut entry = self.records[self.record_len];
            entry.bus = bus;
            entry.node = node;
            entry.reg = reg;
            entry.raw = raw;
            entry.len = bytes.len().min(8);
            entry.payload[..entry.len].copy_from_slice(&bytes[..entry.len]);
            self.records[self.record_len] = entry;
            self.record_len += 1;
        }
    }

    impl BusAccess for MockBus {
        fn supported_buses(&self) -> u32 {
            crate::codec::BUS_CAP_LOCAL | 0x03
        }
        fn firmware_version(&self) -> u32 {
            0x0002_0007
        }
        fn local_read(&mut self, reg: u16, out: &mut [u8]) -> Result<(), StatusCode> {
            self.local.read(reg, out)
        }
        fn local_write(&mut self, reg: u16, bytes: &[u8]) -> Result<(), StatusCode> {
            self.local.write(reg, bytes)
        }
        fn write(
            &mut self,
            bus: u8,
            node: u8,
            reg: u16,
            bytes: &[u8],
        ) -> Result<(), StatusCode> {
            self.record(bus, node, reg, bytes, false);
            Ok(())
        }
        fn read(&mut self, bus: u8, node: u8, reg: u16, out: &mut [u8]) -> Result<(), StatusCode> {
            self.record(bus, node, reg, &[], false);
            if bus == BUS_LOCAL && reg == LOCAL_REG_MODE_STATE {
                if out.is_empty() {
                    return Err(StatusCode::InvalidLength);
                }
                out[0] = self.local.mode_state();
            } else {
                for byte in out.iter_mut() {
                    *byte = 0x5A;
                }
            }
            Ok(())
        }
        fn send_packet(&mut self, bus: u8, packet: &[u8]) -> Result<(), StatusCode> {
            self.record(bus, NODE_ALL, 0xFFFF, packet, false);
            Ok(())
        }
        fn scan_i2c(&mut self, _bus: u8, mask: &mut [u8; SCAN_MASK_LEN]) -> Result<(), StatusCode> {
            mask.copy_from_slice(&self.scan_mask);
            Ok(())
        }
        fn broadcast_disarm(&mut self) -> Result<(), StatusCode> {
            self.disarms += 1;
            self.armed = false;
            Ok(())
        }
        fn all_disarmed(&mut self) -> bool {
            !self.armed
        }
        fn set_passthrough_active(&mut self, active: bool) {
            self.active = active;
            self.local.set_mode_state(active);
        }
        fn raw_write(&mut self, bus: u8, node: u8, payload: &[u8]) -> Result<(), StatusCode> {
            self.record(bus, node, 0, payload, true);
            Ok(())
        }
        fn raw_read(&mut self, bus: u8, node: u8, out: &mut [u8]) -> Result<usize, StatusCode> {
            self.record(bus, node, 0, &[], true);
            let n = out.len().min(self.raw_read_data.len());
            out[..n].copy_from_slice(&self.raw_read_data[..n]);
            Ok(n)
        }
    }

    type Server = PassthroughServer<TestStream<512>, TestStream<512>, MockBus>;

    fn request(frame: Frame<'_>) -> ([u8; MAX_FRAME_LEN], usize) {
        let mut bytes = [0u8; MAX_FRAME_LEN];
        let len = encode_frame(&frame, &mut bytes).unwrap();
        (bytes, len)
    }

    fn status_of(bytes: &[u8]) -> StatusCode {
        decode_frame(bytes).unwrap().status()
    }

    fn enter(server: &mut Server, now_ms: u32) -> StatusCode {
        let (bytes, len) = request(Frame::request(OP_ENTER, BUS_BROADCAST_ALL, NODE_ALL, 0, &[]));
        let mut out = [0u8; MAX_FRAME_LEN];
        let n = server.handle_frame(&bytes[..len], now_ms, &mut out).unwrap();
        status_of(&out[..n])
    }

    #[test]
    fn corrupted_frame_is_rejected_without_leaving_mode() {
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new());
        assert_eq!(enter(&mut server, 0), StatusCode::Ok);
        let disarms = server.buses().disarms;
        let records = server.buses().record_len;

        let (mut bytes, len) = request(Frame::request(OP_READ, 0, 0x40, 0x144, &[]));
        bytes[len - 1] ^= 0xFF;
        let mut out = [0u8; MAX_FRAME_LEN];
        let n = server.handle_frame(&bytes[..len], 10, &mut out).unwrap();
        assert_eq!(status_of(&out[..n]), StatusCode::InvalidCrc);
        assert!(server.is_active());
        assert_eq!(server.buses().disarms, disarms);
        assert_eq!(server.buses().record_len, records);
    }

    #[test]
    fn entry_is_refused_while_armed() {
        let mut bus = MockBus::new();
        bus.armed = true;
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), bus);
        assert_eq!(enter(&mut server, 0), StatusCode::NotDisarmed);
        assert!(!server.is_active());
        assert_eq!(server.buses().disarms, 0);
    }

    #[test]
    fn entry_broadcasts_disarm_and_sets_local_mode() {
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new());
        assert_eq!(enter(&mut server, 0), StatusCode::Ok);
        assert!(server.is_active());
        assert!(server.buses().active);
        assert_eq!(server.buses().disarms, 1);
        assert_eq!(server.buses().local.mode_state(), 1);
    }

    #[test]
    fn register_and_raw_frames_require_passthrough() {
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new());
        let mut out = [0u8; MAX_FRAME_LEN];
        for frame in [
            Frame::request(OP_READ, 0, 0x40, 0x144, &[0; 4]),
            Frame::raw_write(0, 0x20, &[1]),
            Frame::raw_read(0, 0x20, 4),
        ] {
            let (bytes, len) = request(frame);
            let n = server.handle_frame(&bytes[..len], 0, &mut out).unwrap();
            assert_eq!(status_of(&out[..n]), StatusCode::NotInPassthrough);
        }
        assert_eq!(server.buses().record_len, 0);
    }

    #[test]
    fn raw_write_and_raw_read_dispatch_to_bus_access() {
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new());
        assert_eq!(enter(&mut server, 0), StatusCode::Ok);
        let mut out = [0u8; MAX_FRAME_LEN];

        let strobe = [bare_strobe()];
        let (bytes, len) = request(Frame::raw_write(0, 0x20, &strobe));
        let n = server.handle_frame(&bytes[..len], 1, &mut out).unwrap();
        let response = decode_frame(&out[..n]).unwrap();
        assert_eq!(response.opcode, RESP_RAW_WRITE);
        assert_eq!(response.status(), StatusCode::Ok);
        let record = server.buses().records[0];
        assert!(record.raw);
        assert_eq!((record.bus, record.node, record.len), (0, 0x20, 1));
        assert_eq!(record.payload[0], strobe[0]);

        let (bytes, len) = request(Frame::raw_read(0, 0x20, 6));
        let n = server.handle_frame(&bytes[..len], 2, &mut out).unwrap();
        let response = decode_frame(&out[..n]).unwrap();
        assert_eq!(response.opcode, crate::codec::RESP_RAW_READ);
        assert_eq!(response.status(), StatusCode::Ok);
        assert_eq!(response.payload, &[0x5A; 6]);
        assert!(server.buses().records[1].raw);
    }

    #[test]
    fn any_valid_command_refreshes_watchdog_without_enter() {
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new())
            .with_watchdog_ms(200);
        assert_eq!(enter(&mut server, 0), StatusCode::Ok);
        let mut out = [0u8; MAX_FRAME_LEN];
        // 100 ms: a read refreshes the sliding window.
        let (bytes, len) = request(Frame::request(OP_READ, 0, 0x40, 0x144, &[0; 4]));
        server.handle_frame(&bytes[..len], 100, &mut out).unwrap();
        assert!(server.poll(299, &mut out).unwrap().is_none());
        assert_eq!(server.poll(300, &mut out).unwrap().map(|n| status_of(&out[..n])), Some(StatusCode::SessionExpired));
        assert!(!server.is_active());
    }

    #[test]
    fn watchdog_expiry_disarms_and_blocks_later_frames() {
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new());
        assert_eq!(enter(&mut server, 0), StatusCode::Ok);
        let disarms = server.buses().disarms;
        let mut out = [0u8; MAX_FRAME_LEN];

        let expired_len = server.poll(500, &mut out).unwrap().unwrap();
        let frame = decode_frame(&out[..expired_len]).unwrap();
        assert_eq!(frame.opcode, RESP_EXIT);
        assert_eq!(frame.status(), StatusCode::SessionExpired);
        assert!(!server.is_active());
        assert!(!server.buses().active);
        assert_eq!(server.buses().local.mode_state(), 0);
        assert_eq!(server.buses().disarms, disarms + 1);

        let (bytes, len) = request(Frame::request(OP_READ, 0, 0x40, 0x144, &[0; 4]));
        let n = server.handle_frame(&bytes[..len], 501, &mut out).unwrap();
        assert_eq!(status_of(&out[..n]), StatusCode::NotInPassthrough);
        assert_eq!(server.buses().record_len, 0);
    }

    #[test]
    fn late_frame_after_expiry_is_answered_with_session_expired() {
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new());
        assert_eq!(enter(&mut server, 0), StatusCode::Ok);
        let (bytes, len) = request(Frame::raw_write(0, 0x20, &[1]));
        let mut out = [0u8; MAX_FRAME_LEN];
        let n = server.handle_frame(&bytes[..len], 800, &mut out).unwrap();
        let frame = decode_frame(&out[..n]).unwrap();
        assert_eq!(frame.opcode, RESP_EXIT);
        assert_eq!(frame.status(), StatusCode::SessionExpired);
        assert_eq!(server.buses().record_len, 0);
    }

    #[test]
    fn keepalive_refreshes_watchdog_and_local_watchdog_is_configurable() {
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new());
        assert_eq!(enter(&mut server, 0), StatusCode::Ok);
        let mut out = [0u8; MAX_FRAME_LEN];
        let (bytes, len) = request(Frame::request(OP_KEEPALIVE, 0, 0, 0, &[]));
        server.handle_frame(&bytes[..len], 400, &mut out).unwrap();
        assert!(server.poll(899, &mut out).unwrap().is_none());
        assert!(server.poll(900, &mut out).unwrap().is_some());

        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new());
        assert_eq!(enter(&mut server, 0), StatusCode::Ok);
        let (bytes, len) = request(Frame::request(
            OP_WRITE,
            BUS_LOCAL,
            0,
            LOCAL_REG_WATCHDOG_TIMEOUT_MS,
            &1000u16.to_le_bytes(),
        ));
        server.handle_frame(&bytes[..len], 0, &mut out).unwrap();
        assert_eq!(server.watchdog_ms(), 1000);
    }

    #[test]
    fn emergency_stop_exits_immediately() {
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new());
        assert_eq!(enter(&mut server, 0), StatusCode::Ok);
        let mut out = [0u8; MAX_FRAME_LEN];
        let (bytes, len) = request(Frame::request(
            OP_EMERGENCY_STOP,
            BUS_BROADCAST_ALL,
            NODE_ALL,
            0,
            &[],
        ));
        let n = server.handle_frame(&bytes[..len], 1, &mut out).unwrap();
        assert_eq!(status_of(&out[..n]), StatusCode::Ok);
        assert!(!server.is_active());
        assert_eq!(server.buses().disarms, 2);
    }

    #[test]
    fn equivalent_streams_produce_byte_identical_responses() {
        let (bytes, len) = request(Frame::request(OP_GET_INFO, BUS_LOCAL, 0, 0, &[]));
        let mut a = PassthroughServer::new(
            TestStream::<256>::new(&bytes[..len]),
            TestStream::<256>::new(&[]),
            MockBus::new(),
        );
        let mut b = PassthroughServer::new(
            TestStream::<512>::new(&bytes[..len]),
            TestStream::<512>::new(&[]),
            MockBus::new(),
        );
        assert!(a.service(0).unwrap());
        assert!(b.service(0).unwrap());
        let (_, stream_a, _) = a.into_parts();
        let (_, stream_b, _) = b.into_parts();
        assert_eq!(stream_a.tx[..stream_a.tx_len], stream_b.tx[..stream_b.tx_len]);
    }

    #[test]
    fn link_loss_exits_without_response() {
        let mut server = Server::new(TestStream::<512>::new(&[]), TestStream::<512>::new(&[]), MockBus::new());
        assert_eq!(enter(&mut server, 0), StatusCode::Ok);
        let disarms = server.buses().disarms;
        assert!(!server.service(1).unwrap());
        assert!(!server.is_active());
        assert_eq!(server.buses().disarms, disarms + 1);
    }

    #[test]
    fn service_once_drains_multiple_frames_without_blocking() {
        let (enter_bytes, enter_len) =
            request(Frame::request(OP_ENTER, BUS_BROADCAST_ALL, NODE_ALL, 0, &[]));
        let (read_bytes, read_len) = request(Frame::request(OP_READ, 0, 0x40, 0x144, &[0; 4]));
        let mut rx = std::vec![];
        rx.extend_from_slice(&enter_bytes[..enter_len]);
        rx.extend_from_slice(&read_bytes[..read_len]);
        let mut server = PassthroughServer::new(
            TestStream::<512>::new(&rx),
            TestStream::<512>::new(&[]),
            MockBus::new(),
        );
        assert_eq!(server.service_once(0).unwrap(), 2);
        assert!(server.is_active());
        assert_eq!(server.buses().record_len, 1);
        let (_, stream, _) = server.into_parts();
        let mut cursor = 0;
        let mut replies = std::vec![];
        while cursor + PT_OVERHEAD <= stream.tx_len {
            let payload_len =
                u16::from_le_bytes([stream.tx[cursor + 7], stream.tx[cursor + 8]]) as usize;
            let len = PT_OVERHEAD + payload_len;
            replies.push(decode_frame(&stream.tx[cursor..cursor + len]).unwrap());
            cursor += len;
        }
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0].opcode, crate::codec::RESP_ENTER);
        assert_eq!(replies[1].opcode, crate::codec::RESP_READ);
    }

    fn bare_strobe() -> u8 {
        0xFF
    }

    #[test]
    fn discover_set_bus_config_and_ota_safety_gating() {
        use crate::codec::{
            crc32_ieee, decode_device_manifest, BUS_CAP_HOST_OTA, RESP_DISCOVER, RESP_OTA_BEGIN,
            RESP_OTA_COMMIT, RESP_OTA_REBOOT, RESP_OTA_WRITE, RESP_SET_BUS_CONFIG,
        };

        struct V2MockBus {
            inner: MockBus,
            last_config: Option<(u8, u32, u16)>,
            ota_buf: [u8; 32],
            ota_len: usize,
            ota_committed: bool,
            ota_rebooted: bool,
        }

        impl BusAccess for V2MockBus {
            fn supported_buses(&self) -> u32 {
                self.inner.supported_buses() | BUS_CAP_HOST_OTA
            }
            fn firmware_version(&self) -> u32 {
                0x0002_0100
            }
            fn local_read(&mut self, reg: u16, out: &mut [u8]) -> Result<(), StatusCode> {
                self.inner.local_read(reg, out)
            }
            fn local_write(&mut self, reg: u16, bytes: &[u8]) -> Result<(), StatusCode> {
                self.inner.local_write(reg, bytes)
            }
            fn write(&mut self, b: u8, n: u8, r: u16, bytes: &[u8]) -> Result<(), StatusCode> {
                self.inner.write(b, n, r, bytes)
            }
            fn read(&mut self, b: u8, n: u8, r: u16, out: &mut [u8]) -> Result<(), StatusCode> {
                self.inner.read(b, n, r, out)
            }
            fn send_packet(&mut self, b: u8, p: &[u8]) -> Result<(), StatusCode> {
                self.inner.send_packet(b, p)
            }
            fn scan_i2c(&mut self, b: u8, m: &mut [u8; SCAN_MASK_LEN]) -> Result<(), StatusCode> {
                self.inner.scan_i2c(b, m)
            }
            fn broadcast_disarm(&mut self) -> Result<(), StatusCode> {
                self.inner.broadcast_disarm()
            }
            fn all_disarmed(&mut self) -> bool {
                self.inner.all_disarmed()
            }
            fn set_passthrough_active(&mut self, a: bool) {
                self.inner.set_passthrough_active(a)
            }
            fn bus_descriptors(&self, out: &mut [BusDescriptor]) -> usize {
                out[0] = BusDescriptor {
                    bus_id: 0x00,
                    mode: BusMode::I2c,
                    default_baud: 400_000,
                    flags: 0,
                };
                out[1] = BusDescriptor {
                    bus_id: 0x10,
                    mode: BusMode::UartFullDuplex,
                    default_baud: 115_200,
                    flags: 0,
                };
                2
            }
            fn configure_bus(
                &mut self,
                bus: u8,
                baud: u32,
                timeout_ms: u16,
            ) -> Result<(), StatusCode> {
                self.last_config = Some((bus, baud, timeout_ms));
                Ok(())
            }
            fn ota_max_chunk(&self) -> u16 {
                16
            }
            fn ota_begin(&mut self, total: u32, _crc: u32, _slot: u8) -> Result<(), StatusCode> {
                self.ota_len = total as usize;
                Ok(())
            }
            fn ota_write(&mut self, offset: u32, chunk: &[u8]) -> Result<(), StatusCode> {
                let off = offset as usize;
                self.ota_buf[off..off + chunk.len()].copy_from_slice(chunk);
                Ok(())
            }
            fn ota_commit(&mut self, crc: u32) -> Result<(), StatusCode> {
                if crc32_ieee(&self.ota_buf[..self.ota_len]) == crc {
                    self.ota_committed = true;
                    Ok(())
                } else {
                    Err(StatusCode::InvalidCrc)
                }
            }
            fn ota_reboot(&mut self) -> Result<(), StatusCode> {
                self.ota_rebooted = true;
                Ok(())
            }
        }

        let mut bus = V2MockBus {
            inner: MockBus::new(),
            last_config: None,
            ota_buf: [0; 32],
            ota_len: 0,
            ota_committed: false,
            ota_rebooted: false,
        };
        bus.inner.armed = true;

        let mut server = PassthroughServer::new(
            TestStream::<512>::new(&[]),
            TestStream::<512>::new(&[]),
            bus,
        );
        let mut out = [0u8; MAX_FRAME_LEN];

        // OP_DISCOVER works in Normal mode and returns BusDescriptor manifest.
        let (req, len) = request(Frame::request(OP_DISCOVER, BUS_BROADCAST_ALL, 0xFF, 0, &[]));
        let n = server.handle_frame(&req[..len], 0, &mut out).unwrap();
        let resp = decode_frame(&out[..n]).unwrap();
        assert_eq!(resp.opcode, RESP_DISCOVER);
        assert_eq!(resp.status(), StatusCode::Ok);
        let mut descs = [BusDescriptor {
            bus_id: 0,
            mode: BusMode::I2c,
            default_baud: 0,
            flags: 0,
        }; 4];
        let (info, count) = decode_device_manifest(resp.payload, &mut descs).unwrap();
        assert_eq!(info.ota_max_chunk, 16);
        assert_eq!(count, 2);
        assert_eq!(descs[1].bus_id, 0x10);
        assert_eq!(descs[1].default_baud, 115_200);

        // OP_OTA_BEGIN refused while armed.
        let image = b"bareboot-v2-ota";
        let crc = crc32_ieee(image);
        let mut begin_payload = [0u8; 9];
        begin_payload[0..4].copy_from_slice(&(image.len() as u32).to_le_bytes());
        begin_payload[4..8].copy_from_slice(&crc.to_le_bytes());
        begin_payload[8] = 1;
        let (req, len) = request(Frame::request(
            OP_OTA_BEGIN,
            BUS_BROADCAST_ALL,
            0xFF,
            0,
            &begin_payload,
        ));
        let n = server.handle_frame(&req[..len], 1, &mut out).unwrap();
        assert_eq!(decode_frame(&out[..n]).unwrap().status(), StatusCode::NotDisarmed);

        // Disarm and run full OTA + OP_SET_BUS_CONFIG.
        server.buses_mut().inner.armed = false;
        let n = server.handle_frame(&req[..len], 2, &mut out).unwrap();
        let resp = decode_frame(&out[..n]).unwrap();
        assert_eq!(resp.opcode, RESP_OTA_BEGIN);
        assert_eq!(resp.status(), StatusCode::Ok);

        let mut write_payload = [0u8; 4 + 15];
        write_payload[0..4].copy_from_slice(&0u32.to_le_bytes());
        write_payload[4..].copy_from_slice(image);
        let (req, len) = request(Frame::request(
            OP_OTA_WRITE,
            BUS_BROADCAST_ALL,
            0xFF,
            0,
            &write_payload,
        ));
        let n = server.handle_frame(&req[..len], 3, &mut out).unwrap();
        assert_eq!(decode_frame(&out[..n]).unwrap().opcode, RESP_OTA_WRITE);

        let (req, len) = request(Frame::request(
            OP_OTA_COMMIT,
            BUS_BROADCAST_ALL,
            0xFF,
            0,
            &crc.to_le_bytes(),
        ));
        let n = server.handle_frame(&req[..len], 4, &mut out).unwrap();
        assert_eq!(decode_frame(&out[..n]).unwrap().opcode, RESP_OTA_COMMIT);
        assert!(server.buses().ota_committed);

        let (req, len) = request(Frame::request(OP_OTA_REBOOT, BUS_BROADCAST_ALL, 0xFF, 0, &[]));
        let n = server.handle_frame(&req[..len], 5, &mut out).unwrap();
        assert_eq!(decode_frame(&out[..n]).unwrap().opcode, RESP_OTA_REBOOT);
        assert!(server.buses().ota_rebooted);

        // Enter passthrough and send OP_SET_BUS_CONFIG.
        let (req, len) = request(Frame::request(OP_ENTER, BUS_BROADCAST_ALL, 0xFF, 0, &[]));
        server.handle_frame(&req[..len], 6, &mut out).unwrap();
        let mut cfg = [0u8; 6];
        cfg[0..4].copy_from_slice(&921_600u32.to_le_bytes());
        cfg[4..6].copy_from_slice(&150u16.to_le_bytes());
        let (req, len) = request(Frame::request(OP_SET_BUS_CONFIG, 0x10, 0, 0, &cfg));
        let n = server.handle_frame(&req[..len], 7, &mut out).unwrap();
        let resp = decode_frame(&out[..n]).unwrap();
        assert_eq!(resp.opcode, RESP_SET_BUS_CONFIG);
        assert_eq!(resp.status(), StatusCode::Ok);
        assert_eq!(server.buses().last_config, Some((0x10, 921_600, 150)));
    }
}
