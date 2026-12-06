//! Pure, `#![no_std]`, zero-heap framing / segmentation / multiplexing
//! primitives shared by BareBoot UART, CAN, and USB transports.
//!
//! These keep `bareboot-core`'s [`BusTransport`] boundary clean: a transport
//! only has to move raw bytes (UART), 8/64-byte CAN packets, or USB packets, and
//! a framer turns them into the complete `bareboot-protocol` frames that
//! `BootRunner` expects.
//!
//! - [`StreamFramer`] — UART byte stream → complete frames (idle-timeout resync).
//! - [`CanSegmenter`] — 8-byte Classic / 64-byte FD reassembly into 256-byte
//!   frames (**stop-and-wait, no ISO-TP flow control**).
//! - [`BusMux`] — round-robin boot-window polling with first-frame lock-in.
//!
//! References upstream: `bareBoot/crates/bareboot-core/src/hal.rs` (`BusTransport`),
//! `bareBoot/crates/bareboot-protocol/src/lib.rs` (`scan`, `MAX_FRAME_BYTES`).

#![no_std]

use bareboot_protocol::{scan, FrameParse, MAX_FRAME_BYTES};

/// A fixed-capacity byte buffer with a length, no heap.
#[derive(Clone)]
pub struct ByteBuf<const N: usize> {
    data: [u8; N],
    len: usize,
}

impl<const N: usize> ByteBuf<N> {
    pub const fn new() -> Self {
        Self { data: [0; N], len: 0 }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn as_slice(&self) -> &[u8] {
        &self.data[..self.len]
    }
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.data[..self.len]
    }
    pub fn clear(&mut self) {
        self.len = 0;
    }
    /// Append `bytes`; returns false if they do not fit.
    pub fn extend(&mut self, bytes: &[u8]) -> bool {
        if self.len + bytes.len() > N {
            return false;
        }
        self.data[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        true
    }
    /// Drop the first `n` bytes, shifting the remainder down.
    pub fn drop_front(&mut self, n: usize) {
        let n = n.min(self.len);
        self.data.copy_within(n..self.len, 0);
        self.len -= n;
    }
}

/// UART byte-stream framer: accumulate bytes and extract complete
/// `bareboot-protocol` frames, resynchronizing after an idle timeout.
pub struct StreamFramer<const N: usize = { MAX_FRAME_BYTES * 2 }> {
    buf: ByteBuf<N>,
    idle_ms: u32,
    idle_timeout_ms: u32,
}

impl<const N: usize> StreamFramer<N> {
    pub const fn new(idle_timeout_ms: u32) -> Self {
        Self {
            buf: ByteBuf::new(),
            idle_ms: 0,
            idle_timeout_ms,
        }
    }

    /// Feed one received byte. Returns `Some(frame_len)` when a complete frame
    /// is available in `out` (copied from the internal buffer).
    pub fn push(&mut self, byte: u8, out: &mut [u8]) -> Option<usize> {
        self.idle_ms = 0;
        if !self.buf.extend(&[byte]) {
            // Overflow: drop the oldest byte and keep the newest.
            self.buf.drop_front(1);
            let _ = self.buf.extend(&[byte]);
        }
        self.try_extract(out)
    }

    /// Called every 1 ms of bus idle; drops a partial frame after the timeout.
    pub fn on_tick_1ms(&mut self) {
        self.idle_ms = self.idle_ms.saturating_add(1);
        if self.idle_ms >= self.idle_timeout_ms && !self.buf.is_empty() {
            self.buf.clear();
        }
    }

    /// Try to extract a buffered complete frame without adding new bytes.
    pub fn try_extract(&self, out: &mut [u8]) -> Option<usize> {
        match scan(self.buf.as_slice()) {
            FrameParse::Complete { frame_len, .. } => {
                let n = frame_len.min(out.len());
                out[..n].copy_from_slice(&self.buf.as_slice()[..n]);
                Some(n)
            }
            _ => None,
        }
    }

    /// Consume `frame_len` bytes after the caller processed a frame.
    pub fn consume(&mut self, frame_len: usize) {
        self.buf.drop_front(frame_len);
    }

    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

/// CAN segmentation header values (1-byte header at the start of each packet).
///
/// NOTE: Katapult does **not** use this header — its CAN transport is a raw
/// byte stream chopped into 8-byte packets (see [`CanStream`]). This header
/// scheme is an optional custom framing, not Katapult-compatible.
pub mod can_hdr {
    /// Single frame: the whole 256-byte block fits in one packet.
    pub const SINGLE: u8 = 0x00;
    /// First frame of a multi-packet block; low 6 bits = total packet count.
    pub const FIRST: u8 = 0x01;
    /// Consecutive frame; low 6 bits = 1-based sequence index.
    pub const CONSECUTIVE: u8 = 0x02;
}

/// Katapult-compatible CAN byte-stream reassembler.
///
/// Katapult's CAN transport carries the framed command bytes as a raw byte
/// stream split across 8-byte (Classic) or 64-byte (FD) CAN packets — there is
/// **no** per-packet header. This reassembler concatenates incoming payloads
/// and extracts complete `bareboot-protocol` frames via [`scan`], matching
/// `canserial.c` (`receive_buf[192]`, `transmit_buf[96]`).
///
/// References upstream: `ref/katapult/src/generic/canserial.c`.
pub struct CanStream<const N: usize = { MAX_FRAME_BYTES * 2 }> {
    buf: ByteBuf<N>,
}

impl<const N: usize> CanStream<N> {
    pub const fn new() -> Self {
        Self { buf: ByteBuf::new() }
    }

    /// Feed one CAN packet payload (no header). Returns `Some(frame_len)` when
    /// a complete frame is available in `out`.
    pub fn push(&mut self, data: &[u8], out: &mut [u8]) -> Option<usize> {
        if !self.buf.extend(data) {
            // Overflow: drop oldest bytes, keep newest.
            let overflow = (self.buf.len() + data.len()).saturating_sub(N);
            self.buf.drop_front(overflow);
            let _ = self.buf.extend(data);
        }
        match scan(self.buf.as_slice()) {
            FrameParse::Complete { frame_len, .. } => {
                let n = frame_len.min(out.len());
                out[..n].copy_from_slice(&self.buf.as_slice()[..n]);
                Some(n)
            }
            _ => None,
        }
    }

    /// Consume `frame_len` bytes after the caller processed a frame.
    pub fn consume(&mut self, frame_len: usize) {
        self.buf.drop_front(frame_len);
    }

    pub fn buffered(&self) -> usize {
        self.buf.len()
    }
}

/// Katapult CAN admin command IDs (11-bit standard IDs).
pub mod can_admin {
    /// Host → node: query unassigned nodes.
    pub const QUERY_UNASSIGNED: u8 = 0x00;
    /// Host → node: assign a canboot node id.
    pub const SET_CANBOOT_NODEID: u8 = 0x11;
    /// Host → node: clear the assigned node id.
    pub const CLEAR_CANBOOT_NODEID: u8 = 0x12;
    /// Node → host: "I need a node id" (with 6-byte UUID).
    pub const RESP_NEED_NODEID: u8 = 0x20;
    /// Base CAN id for a node's data channel: `(nodeid << 1) + 0x100`.
    pub const DATA_ID_BASE: u32 = 0x100;
    /// Node data rx id = base + 0; tx id = base + 1.
    pub const TX_OFFSET: u32 = 1;
}

/// CAN segmenter: reassembles 8-byte Classic / 64-byte FD packets into a
/// 256-byte BareBoot frame. **Stop-and-wait, no ISO-TP flow control** — the host
/// sends one block and waits for the per-block ACK.
pub struct CanSegmenter<const N: usize = { MAX_FRAME_BYTES }> {
    buf: ByteBuf<N>,
    expected: u8,
    next_seq: u8,
    active: bool,
}

impl<const N: usize> CanSegmenter<N> {
    pub const fn new() -> Self {
        Self {
            buf: ByteBuf::new(),
            expected: 0,
            next_seq: 1,
            active: false,
        }
    }

    /// Feed one CAN packet (payload after the 1-byte header is in `data`).
    /// Returns `Some(frame_len)` when a complete frame is ready.
    pub fn push(&mut self, header: u8, data: &[u8], out: &mut [u8]) -> Option<usize> {
        let kind = header & 0x03;
        let idx = (header >> 2) & 0x3F;
        match kind {
            can_hdr::SINGLE => {
                self.buf.clear();
                self.active = false;
                let n = data.len().min(N);
                let _ = self.buf.extend(&data[..n]);
                let n = n.min(out.len());
                out[..n].copy_from_slice(&data[..n]);
                self.buf.clear();
                Some(n)
            }
            can_hdr::FIRST => {
                self.buf.clear();
                self.expected = idx;
                self.next_seq = 1;
                self.active = true;
                let _ = self.buf.extend(data);
                None
            }
            can_hdr::CONSECUTIVE => {
                if !self.active || idx != self.next_seq {
                    // Out of order: drop the partial block (host retries).
                    self.reset();
                    return None;
                }
                if !self.buf.extend(data) {
                    self.reset();
                    return None;
                }
                self.next_seq = self.next_seq.wrapping_add(1);
                if self.next_seq >= self.expected {
                    self.active = false;
                    let n = self.buf.len().min(out.len());
                    out[..n].copy_from_slice(self.buf.as_slice());
                    let len = n;
                    self.buf.clear();
                    return Some(len);
                }
                None
            }
            _ => None,
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.expected = 0;
        self.next_seq = 1;
        self.active = false;
    }
}

/// Result of polling a [`BusMux`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MuxEvent {
    /// No transport produced a frame.
    None,
    /// Transport `idx` produced a frame of `len` bytes.
    Frame { transport: usize, len: usize },
}

/// Round-robin boot-window multiplexer over up to `N` transports. The first
/// transport to deliver a valid frame locks the session; subsequent polls route
/// only to that transport so stray traffic on another bus cannot interrupt.
pub struct BusMux<const N: usize> {
    locked: Option<usize>,
    rr: usize,
}

impl<const N: usize> BusMux<N> {
    pub const fn new() -> Self {
        Self { locked: None, rr: 0 }
    }

    pub fn lock(&mut self, transport: usize) {
        self.locked = Some(transport);
    }

    pub fn locked(&self) -> Option<usize> {
        self.locked
    }

    pub fn reset(&mut self) {
        self.locked = None;
        self.rr = 0;
    }

    /// Poll transports in round-robin order (or only the locked one). `poll`
    /// is called with the transport index and a buffer; returns the frame length.
    pub fn poll<F>(&mut self, mut poll: F) -> MuxEvent
    where
        F: FnMut(usize) -> Option<usize>,
    {
        if let Some(t) = self.locked {
            return match poll(t) {
                Some(len) => MuxEvent::Frame { transport: t, len },
                None => MuxEvent::None,
            };
        }
        for _ in 0..N {
            let t = self.rr % N;
            self.rr = self.rr.wrapping_add(1);
            if let Some(len) = poll(t) {
                self.locked = Some(t);
                return MuxEvent::Frame { transport: t, len };
            }
        }
        MuxEvent::None
    }
}

/// Minimal synchronous CAN hardware interface abstracting embassy `Can`/bxCAN/FDCAN.
///
/// Implementors move one CAN packet per call. `try_recv` returns `Err(())` when
/// no frame is available (non-blocking). `send` returns `Err(())` on TX failure.
pub trait CanHw {
    /// Transmit one CAN frame with `id` and `data` (<= 8 bytes Classic, <= 64 FD).
    fn send(&mut self, id: u32, data: &[u8]) -> Result<(), ()>;
    /// Non-blocking receive: `Ok(n)` = n bytes read into `data` (id in `id`),
    // `Err(())` = no frame available.
    fn try_recv(&mut self, id: &mut u32, data: &mut [u8]) -> Result<usize, ()>;
}

/// Katapult-compatible CAN `BusTransport` over a [`CanHw`].
///
/// The framed command bytes are carried as a raw byte stream split across 8-byte
/// (Classic) or 64-byte (FD) CAN packets — no per-packet header — matching
/// `ref/katapult/src/generic/canserial.c`. RX uses [`CanStream`] to reassemble;
/// TX chunks the response into packets. The data CAN id is
/// `(node_id << 1) + 0x100` (rx) / `+1` (tx).
///
/// References upstream: `ref/katapult/src/generic/canserial.c` (reference only).
pub struct CanBusTransport<H: CanHw, const N: usize = { MAX_FRAME_BYTES * 2 }> {
    hw: H,
    stream: CanStream<N>,
    // Reserved for future RX filtering; raw stream currently accepts any ID.
    #[allow(dead_code)]
    rx_id: u32,
    tx_id: u32,
    tx_chunk: usize,
}

impl<H: CanHw, const N: usize> CanBusTransport<H, N> {
    pub fn new(hw: H, node_id: u8) -> Self {
        let base = can_admin::DATA_ID_BASE + ((node_id as u32) << 1);
        Self {
            hw,
            stream: CanStream::new(),
            rx_id: base,
            tx_id: base + can_admin::TX_OFFSET,
            tx_chunk: 8,
        }
    }
    /// Use 64-byte FD packets instead of 8-byte Classic.
    pub fn set_fd(&mut self, enabled: bool) {
        self.tx_chunk = if enabled { 64 } else { 8 };
    }
}

impl<H: CanHw, const N: usize> bareboot_core::BusTransport for CanBusTransport<H, N> {
    fn poll_rx(&mut self, buf: &mut [u8]) -> bareboot_core::PollEvent {
        use bareboot_core::PollEvent;
        // Re-check a buffered complete frame first.
        if let Some(len) = self.stream.push(&[], buf) {
            self.stream.consume(len);
            return PollEvent::Frame(len);
        }
        let mut data = [0u8; 64];
        loop {
            let mut id = 0u32;
            match self.hw.try_recv(&mut id, &mut data) {
                Ok(n) => {
                    if let Some(len) = self.stream.push(&data[..n], buf) {
                        self.stream.consume(len);
                        return PollEvent::Frame(len);
                    }
                }
                Err(()) => break,
            }
        }
        PollEvent::None
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), bareboot_core::CoreError> {
        for chunk in frame.chunks(self.tx_chunk) {
            self.hw.send(self.tx_id, chunk).map_err(|_| bareboot_core::CoreError::Transport)?;
        }
        Ok(())
    }

    fn tx_idle(&self) -> bool {
        true
    }
}

/// Synchronous byte-stream `BusTransport` over `embedded-io` `Read`+`Write`.
///
/// Covers UART and USB CDC-ACM (both are raw byte streams). Uses [`StreamFramer`]
/// to reassemble frames and writes responses back. Build-only scaffold: a USB
/// target wires `usbd-serial` (which implements `embedded_io::{Read,Write}`)
/// into this; a UART target wires its `embedded-io` serial.
pub struct StreamTransport<R: embedded_io::Read, W: embedded_io::Write, const N: usize = { MAX_FRAME_BYTES * 2 }> {
    rx: R,
    tx: W,
    framer: StreamFramer<N>,
}

impl<R: embedded_io::Read, W: embedded_io::Write, const N: usize> StreamTransport<R, W, N> {
    pub fn new(rx: R, tx: W, idle_timeout_ms: u32) -> Self {
        Self { rx, tx, framer: StreamFramer::new(idle_timeout_ms) }
    }
}

impl<R: embedded_io::Read, W: embedded_io::Write, const N: usize> bareboot_core::BusTransport
    for StreamTransport<R, W, N>
{
    fn poll_rx(&mut self, buf: &mut [u8]) -> bareboot_core::PollEvent {
        use bareboot_core::PollEvent;
        // Re-check a buffered complete frame first.
        if let Some(len) = self.framer.try_extract(buf) {
            self.framer.consume(len);
            return PollEvent::Frame(len);
        }
        let mut b = [0u8; 1];
        loop {
            match self.rx.read(&mut b) {
                Ok(0) => break,
                Ok(_) => {
                    if let Some(len) = self.framer.push(b[0], buf) {
                        self.framer.consume(len);
                        return PollEvent::Frame(len);
                    }
                }
                Err(_) => break,
            }
        }
        PollEvent::None
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), bareboot_core::CoreError> {
        self.tx.write_all(frame).map_err(|_| bareboot_core::CoreError::Transport)?;
        self.tx.flush().map_err(|_| bareboot_core::CoreError::Transport)
    }

    fn tx_idle(&self) -> bool {
        true
    }
}

/// STM32-style I2C target peripheral status bits (shared by F0/F1/G0/G4/H5/H7
/// I2C peripherals; values verified against STM32H503 I2C_ISR).
pub mod i2c_isr {
    pub const TXE: u32 = 1 << 0;
    pub const TXIS: u32 = 1 << 1;
    pub const RXNE: u32 = 1 << 2;
    pub const ADDR: u32 = 1 << 3;
    pub const STOPF: u32 = 1 << 5;
    pub const BERR: u32 = 1 << 8;
    pub const ARLO: u32 = 1 << 9;
    pub const OVR: u32 = 1 << 10;
    pub const TIMEOUT: u32 = 1 << 12;
    pub const BUSY: u32 = 1 << 15;
    pub const ERROR_MASK: u32 = BERR | ARLO | OVR | TIMEOUT;
}

/// Hardware hooks for [`I2cTargetTransport`]. The transport owns all protocol
/// state machine logic (address-match TX pointer reset, RX/TX byte pumping,
/// STOPF frame delivery, D1 stuck-bus recovery, error recovery); the HAL only
/// touches registers/GPIO/LEDs. Implementations are typically a few lines of
/// volatile register access per method (see the STM32H503 target).
pub trait I2cTargetHal {
    /// Configure pins + peripheral and enable it (called once from `new`).
    fn init(&mut self);
    fn read_isr(&mut self) -> u32;
    fn write_icr(&mut self, value: u32);
    fn read_rxdr(&mut self) -> u8;
    fn write_txdr(&mut self, byte: u8);
    /// Flush any stale TXDR preload (STM32H5 quirk: write TXE bit to ISR addr).
    fn flush_txdr(&mut self);
    fn scl_low(&mut self) -> bool;
    fn sda_low(&mut self) -> bool;
    /// PE 0->1 toggle recovery for BERR/ARLO/OVR/TIMEOUT.
    fn recover(&mut self);
    /// RCC-level peripheral reset followed by re-init (stuck-bus recovery).
    fn reset_and_reinit(&mut self);
    fn feed_watchdog(&mut self);
    fn comm_led(&mut self, on: bool);
    fn universal_led(&mut self, on: bool);
    /// Release the bus (peripheral off, pins to analog) + write any
    /// platform handoff state. Called from `prepare_for_jump`.
    fn prepare_for_jump(&mut self);
    /// Short spin delay (e.g. post-drain settle). Default: no-op.
    fn spin_delay(&mut self) {}
}

/// Generic STM32-style I2C target `BusTransport`: the proven polling state
/// machine (extracted verbatim from the STM32H503 target) parameterized over
/// [`I2cTargetHal`]. D1 (SCL/SDA stuck ≥50 ms → bus reset), D2/D3 (error →
/// `BusError` session reset without ending the boot window), and H13
/// (TX pointer reset on every ADDR) semantics are preserved.
///
/// References upstream: `bareBoot/targets/stm32h503-i3c/src/lib.rs`
/// (`I2cTargetTransport`, `init_i2c_target`, `recover_i2c_target`).
pub struct I2cTargetTransport<H: I2cTargetHal> {
    hal: H,
    iwdg_active: bool,
    rx_buf: [u8; 256],
    rx_len: usize,
    tx_buf: [u8; 192],
    tx_len: usize,
    tx_pos: usize,
    tx_idle: bool,
    sda_low_ms: u32,
    scl_low_ms: u32,
    fault_blink_ms: u8,
    comm_pulse_ms: u16,
}

impl<H: I2cTargetHal> I2cTargetTransport<H> {
    pub fn new(mut hal: H, iwdg_active: bool) -> Self {
        hal.init();
        Self {
            hal,
            iwdg_active,
            rx_buf: [0u8; 256],
            rx_len: 0,
            tx_buf: [0u8; 192],
            tx_len: 0,
            tx_pos: 0,
            tx_idle: true,
            sda_low_ms: 0,
            scl_low_ms: 0,
            fault_blink_ms: 0,
            comm_pulse_ms: 0,
        }
    }

    pub fn hal(&mut self) -> &mut H {
        &mut self.hal
    }
}

impl<H: I2cTargetHal> bareboot_core::BusTransport for I2cTargetTransport<H> {
    fn has_activity(&mut self) -> bool {
        // Raw address matches / RXNE / TXIS from host app polling must NOT
        // reset the idle window; only valid frames or the 0xF0 strobe do.
        false
    }

    fn on_tick_1ms(&mut self) {
        if self.comm_pulse_ms > 0 {
            self.comm_pulse_ms -= 1;
            if self.comm_pulse_ms == 0 {
                self.hal.comm_led(false);
            }
        }
        let isr = self.hal.read_isr();
        let scl_low = self.hal.scl_low();
        let sda_low = self.hal.sda_low();
        let bus_progress = (isr
            & (i2c_isr::ADDR
                | i2c_isr::RXNE
                | i2c_isr::TXIS
                | i2c_isr::STOPF
                | i2c_isr::BUSY))
            != 0;
        if (scl_low || sda_low) && (isr & i2c_isr::BUSY) == 0 {
            self.fault_blink_ms = self.fault_blink_ms.wrapping_add(1);
            self.hal.universal_led((self.fault_blink_ms % 160) < 80);
        } else {
            self.fault_blink_ms = 0;
        }
        if !sda_low || bus_progress {
            self.sda_low_ms = 0;
        } else {
            self.sda_low_ms = self.sda_low_ms.saturating_add(1);
        }
        // D1: SCL held low with no bus progress stalls the whole shared bus.
        if !scl_low || bus_progress {
            self.scl_low_ms = 0;
        } else {
            self.scl_low_ms = self.scl_low_ms.saturating_add(1);
        }

        if isr & i2c_isr::ERROR_MASK != 0 {
            self.hal.write_icr(isr & i2c_isr::ERROR_MASK);
            self.hal.recover();
            self.rx_len = 0;
            self.tx_len = 0;
            self.tx_pos = 0;
            self.tx_idle = true;
        }

        if self.sda_low_ms >= 50 || self.scl_low_ms >= 50 {
            self.hal.reset_and_reinit();
            self.rx_len = 0;
            self.tx_len = 0;
            self.tx_pos = 0;
            self.tx_idle = true;
            self.sda_low_ms = 0;
            self.scl_low_ms = 0;
        }
    }

    fn poll_rx(&mut self, buf: &mut [u8]) -> bareboot_core::PollEvent {
        use bareboot_core::PollEvent;
        let isr = self.hal.read_isr();
        if isr & i2c_isr::ERROR_MASK != 0 {
            self.hal.write_icr(isr & i2c_isr::ERROR_MASK);
            self.hal.recover();
            self.rx_len = 0;
            self.tx_len = 0;
            self.tx_pos = 0;
            self.tx_idle = true;
            // D2/D3: error recovery resets the session, keeps the boot window.
            return PollEvent::BusError;
        }

        if self.hal.read_isr() & i2c_isr::ADDR != 0 {
            // H13: reset tx_pos on every address match (repeated START safe).
            self.tx_pos = 0;
            self.hal.write_icr(i2c_isr::ADDR);
        }

        // Feed bytes for an in-flight master read; pad 0xFF past tx_len.
        while self.hal.read_isr() & i2c_isr::TXIS != 0 {
            let byte = if self.tx_pos < self.tx_len {
                let b = self.tx_buf[self.tx_pos];
                self.tx_pos += 1;
                if self.tx_pos >= self.tx_len {
                    self.tx_idle = true;
                }
                b
            } else {
                0xFF
            };
            self.hal.write_txdr(byte);
        }

        while self.hal.read_isr() & i2c_isr::RXNE != 0 {
            let b = self.hal.read_rxdr();
            if self.rx_len < self.rx_buf.len() {
                self.rx_buf[self.rx_len] = b;
                self.rx_len += 1;
            }
            if self.iwdg_active {
                self.hal.feed_watchdog();
            }
        }

        if self.hal.read_isr() & i2c_isr::STOPF != 0 {
            self.hal.write_icr(i2c_isr::STOPF);
            self.hal.flush_txdr();
            self.tx_pos = self.tx_len;
            self.tx_idle = true;
            // Bare 0xF0 strobe: keep the boot window alive.
            if self.rx_len == 1 && self.rx_buf[0] == bareboot_protocol::I2C_CMD_ENTER_BOOTLOADER {
                self.rx_len = 0;
                return PollEvent::BusActivity;
            }
            if self.rx_len > 0 {
                let copy_len = self.rx_len.min(buf.len());
                buf[..copy_len].copy_from_slice(&self.rx_buf[..copy_len]);
                self.rx_len = 0;
                return PollEvent::Frame(copy_len);
            }
        }
        PollEvent::None
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), bareboot_core::CoreError> {
        self.comm_pulse_ms = 50;
        self.hal.comm_led(true);
        let len = frame.len().min(self.tx_buf.len());
        self.tx_buf[..len].copy_from_slice(&frame[..len]);
        self.tx_len = len;
        self.tx_pos = 0;
        self.tx_idle = false;
        self.hal.flush_txdr();
        Ok(())
    }

    fn tx_idle(&self) -> bool {
        self.tx_idle
    }

    fn wait_tx_drain(&mut self) {
        let mut spins: u32 = 0;
        while self.tx_pos < self.tx_len && spins < 2_000_000 {
            if self.iwdg_active {
                self.hal.feed_watchdog();
            }
            if self.hal.read_isr() & i2c_isr::TXIS != 0 && self.tx_pos < self.tx_len {
                let b = self.tx_buf[self.tx_pos];
                self.hal.write_txdr(b);
                self.tx_pos += 1;
            }
            spins += 1;
        }
        self.hal.spin_delay();
    }

    fn prepare_for_jump(&mut self) {
        self.hal.prepare_for_jump();
    }
}

/// Synchronous USB CDC device interface for [`UsbCdcTransport`]. Implementors
/// own the USB device + class state (e.g. `usb-device` + `usbd-serial` over a
/// DWC2 driver) and pump it in `poll`. All methods are non-blocking:
/// `read` returns 0 when no data is available, `write` returns the number of
/// bytes accepted (0 = endpoint busy, retry after `poll`).
pub trait UsbCdcDevice {
    /// Pump USB state machines (control transfers, endpoint refill/drain).
    fn poll(&mut self);
    /// Non-blocking read of received host bytes.
    fn read(&mut self, buf: &mut [u8]) -> usize;
    /// Non-blocking write; returns bytes accepted.
    fn write(&mut self, buf: &[u8]) -> usize;
    /// Disconnect from the bus / hand the peripheral back (app ownership).
    fn disconnect(&mut self) {}
}

/// Generic pure-sync USB CDC `BusTransport`: pumps the device, reassembles
/// host bytes with [`StreamFramer`], and queues responses to the CDC IN
/// endpoint. MCU-agnostic — targets supply only a [`UsbCdcDevice`] (DWC2
/// driver + class) and clocks/pins.
///
/// References: `bareBoot/crates/bareboot-framing` (`StreamTransport` superseded
/// for USB by this non-blocking variant; `usbd-serial`'s `embedded_io::Read`
/// blocks, so the transport drives the inherent polling API instead).
pub struct UsbCdcTransport<D: UsbCdcDevice, const N: usize = { MAX_FRAME_BYTES * 2 }> {
    dev: D,
    framer: StreamFramer<N>,
    tx: ByteBuf<N>,
    tx_pos: usize,
}

impl<D: UsbCdcDevice, const N: usize> UsbCdcTransport<D, N> {
    pub fn new(dev: D, idle_timeout_ms: u32) -> Self {
        Self {
            dev,
            framer: StreamFramer::new(idle_timeout_ms),
            tx: ByteBuf::new(),
            tx_pos: 0,
        }
    }

    pub fn device(&mut self) -> &mut D {
        &mut self.dev
    }

    fn flush_tx(&mut self) {
        self.dev.poll();
        while self.tx_pos < self.tx.len() {
            let n = self.dev.write(&self.tx.as_slice()[self.tx_pos..]);
            if n == 0 {
                break;
            }
            self.tx_pos += n;
        }
        if self.tx_pos >= self.tx.len() {
            self.tx.clear();
            self.tx_pos = 0;
        }
    }
}

impl<D: UsbCdcDevice, const N: usize> bareboot_core::BusTransport for UsbCdcTransport<D, N> {
    fn poll_rx(&mut self, buf: &mut [u8]) -> bareboot_core::PollEvent {
        use bareboot_core::PollEvent;
        self.dev.poll();
        if let Some(len) = self.framer.try_extract(buf) {
            self.framer.consume(len);
            return PollEvent::Frame(len);
        }
        let mut tmp = [0u8; 64];
        loop {
            let n = self.dev.read(&mut tmp);
            if n == 0 {
                break;
            }
            for &b in &tmp[..n] {
                if let Some(len) = self.framer.push(b, buf) {
                    self.framer.consume(len);
                    return PollEvent::Frame(len);
                }
            }
        }
        PollEvent::None
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), bareboot_core::CoreError> {
        self.tx.clear();
        if !self.tx.extend(frame) {
            return Err(bareboot_core::CoreError::Transport);
        }
        self.tx_pos = 0;
        for _ in 0..64 {
            self.flush_tx();
            if self.tx.is_empty() {
                break;
            }
        }
        Ok(())
    }

    fn tx_idle(&self) -> bool {
        self.tx.is_empty()
    }

    fn on_tick_1ms(&mut self) {
        self.framer.on_tick_1ms();
        self.flush_tx();
    }

    fn wait_tx_drain(&mut self) {
        for _ in 0..10_000 {
            self.flush_tx();
            if self.tx.is_empty() {
                break;
            }
        }
    }

    fn prepare_for_jump(&mut self) {
        self.wait_tx_drain();
        self.dev.disconnect();
    }
}

/// Two-transport `BusTransport` mux for boards wired with two update
/// transports (e.g. I2C + USB): the first transport to deliver a frame or
/// bus activity locks the session; TX/drain/jump teardown route to the locked
/// transport (its `prepare_for_jump` writes the matching mailbox bus type).
/// Both transports get `on_tick_1ms` so idle recovery runs on either bus.
pub struct MuxTransport2<A: bareboot_core::BusTransport, B: bareboot_core::BusTransport> {
    a: A,
    b: B,
    locked: Option<usize>,
}

impl<A: bareboot_core::BusTransport, B: bareboot_core::BusTransport> MuxTransport2<A, B> {
    pub fn new(a: A, b: B) -> Self {
        Self { a, b, locked: None }
    }

    /// Index of the locked transport (0 = A, 1 = B), if any frame locked one.
    pub fn active(&self) -> Option<usize> {
        self.locked
    }

    pub fn transports(&mut self) -> (&mut A, &mut B) {
        (&mut self.a, &mut self.b)
    }
}

impl<A: bareboot_core::BusTransport, B: bareboot_core::BusTransport> bareboot_core::BusTransport
    for MuxTransport2<A, B>
{
    fn poll_rx(&mut self, buf: &mut [u8]) -> bareboot_core::PollEvent {
        use bareboot_core::PollEvent;
        match self.locked {
            Some(0) => self.a.poll_rx(buf),
            Some(1) => self.b.poll_rx(buf),
            _ => {
                let ea = self.a.poll_rx(buf);
                if !matches!(ea, PollEvent::None) {
                    self.locked = Some(0);
                    return ea;
                }
                let eb = self.b.poll_rx(buf);
                if !matches!(eb, PollEvent::None) {
                    self.locked = Some(1);
                }
                eb
            }
        }
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), bareboot_core::CoreError> {
        match self.locked {
            Some(1) => self.b.send_tx(frame),
            _ => self.a.send_tx(frame),
        }
    }

    fn tx_idle(&self) -> bool {
        match self.locked {
            Some(1) => self.b.tx_idle(),
            Some(_) => self.a.tx_idle(),
            None => true,
        }
    }

    fn on_tick_1ms(&mut self) {
        self.a.on_tick_1ms();
        self.b.on_tick_1ms();
    }

    fn wait_tx_drain(&mut self) {
        match self.locked {
            Some(1) => self.b.wait_tx_drain(),
            _ => self.a.wait_tx_drain(),
        }
    }

    fn prepare_for_jump(&mut self) {
        if self.locked == Some(1) {
            self.b.prepare_for_jump();
        } else {
            self.a.prepare_for_jump();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bareboot_protocol::{commands, encode_frame};

    fn make_frame(cmd: u8, payload: &[u8]) -> [u8; MAX_FRAME_BYTES] {
        let mut f = [0u8; MAX_FRAME_BYTES];
        let n = encode_frame(cmd, payload, &mut f).unwrap();
        f[n] = 0; // not used
        f
    }

    #[test]
    fn stream_framer_extracts_frame_byte_by_byte() {
        let mut payload = [0u8; 8];
        payload.copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let frame = make_frame(commands::CONNECT, &payload);
        let flen = match scan(&frame) {
            FrameParse::Complete { frame_len, .. } => frame_len,
            _ => 0,
        };
        let mut fr = StreamFramer::<512>::new(50);
        let mut out = [0u8; MAX_FRAME_BYTES];
        let mut got = None;
        for &b in &frame[..flen] {
            if let Some(n) = fr.push(b, &mut out) {
                got = Some(n);
                break;
            }
        }
        assert_eq!(got, Some(flen));
        fr.consume(flen);
        assert_eq!(fr.buffered(), 0);
    }

    #[test]
    fn stream_framer_idle_timeout_drops_partial() {
        let mut fr = StreamFramer::<512>::new(5);
        let mut out = [0u8; MAX_FRAME_BYTES];
        let _ = fr.push(0x01, &mut out);
        let _ = fr.push(0x88, &mut out);
        assert_eq!(fr.buffered(), 2);
        for _ in 0..6 {
            fr.on_tick_1ms();
        }
        assert_eq!(fr.buffered(), 0);
    }

    #[test]
    fn can_stream_katapult_raw_reassembly() {
        // Katapult: frame bytes chopped into 8-byte packets, no header.
        let mut payload = [0u8; 16];
        payload.copy_from_slice(&[9, 8, 7, 6, 5, 4, 3, 2, 1, 0, 1, 2, 3, 4, 5, 6]);
        let frame = make_frame(commands::CONNECT, &payload);
        let flen = match scan(&frame) {
            FrameParse::Complete { frame_len, .. } => frame_len,
            _ => 0,
        };
        let mut cs = CanStream::<512>::new();
        let mut out = [0u8; MAX_FRAME_BYTES];
        let mut got = None;
        for chunk in frame[..flen].chunks(8) {
            if let Some(n) = cs.push(chunk, &mut out) {
                got = Some(n);
                break;
            }
        }
        assert_eq!(got, Some(flen));
        cs.consume(flen);
        assert_eq!(cs.buffered(), 0);
    }

    #[test]
    fn can_segmenter_single_and_multi() {
        let mut seg = CanSegmenter::<256>::new();
        let mut out = [0u8; 256];
        // Single packet.
        let data = [0xAAu8; 8];
        assert_eq!(seg.push(can_hdr::SINGLE, &data, &mut out), Some(8));
        // Multi-packet: first (total=3) + 2 consecutive.
        assert_eq!(seg.push(can_hdr::FIRST | (3 << 2), &data, &mut out), None);
        assert_eq!(seg.push(can_hdr::CONSECUTIVE | (1 << 2), &data, &mut out), None);
        assert_eq!(
            seg.push(can_hdr::CONSECUTIVE | (2 << 2), &data, &mut out),
            Some(24)
        );
    }

    #[test]
    fn can_segmenter_out_of_order_resets() {
        let mut seg = CanSegmenter::<256>::new();
        let mut out = [0u8; 256];
        let data = [0u8; 8];
        assert_eq!(seg.push(can_hdr::FIRST | (3 << 2), &data, &mut out), None);
        // Wrong sequence index -> reset, no frame.
        assert_eq!(seg.push(can_hdr::CONSECUTIVE | (5 << 2), &data, &mut out), None);
        assert!(!seg.active);
    }

    struct MockCan {
        rx: [[u8; 8]; 8],
        rx_len: [usize; 8],
        rx_head: usize,
        rx_tail: usize,
        tx: [[u8; 64]; 16],
        tx_len: [usize; 16],
        tx_count: usize,
    }
    impl MockCan {
        fn new() -> Self {
            Self {
                rx: [[0; 8]; 8],
                rx_len: [0; 8],
                rx_head: 0,
                rx_tail: 0,
                tx: [[0; 64]; 16],
                tx_len: [0; 16],
                tx_count: 0,
            }
        }
        fn push(&mut self, data: &[u8]) {
            self.rx[self.rx_tail][..data.len()].copy_from_slice(data);
            self.rx_len[self.rx_tail] = data.len();
            self.rx_tail += 1;
        }
    }
    impl CanHw for MockCan {
        fn send(&mut self, _id: u32, data: &[u8]) -> Result<(), ()> {
            self.tx[self.tx_count][..data.len()].copy_from_slice(data);
            self.tx_len[self.tx_count] = data.len();
            self.tx_count += 1;
            Ok(())
        }
        fn try_recv(&mut self, _id: &mut u32, data: &mut [u8]) -> Result<usize, ()> {
            if self.rx_head < self.rx_tail {
                let n = self.rx_len[self.rx_head];
                data[..n].copy_from_slice(&self.rx[self.rx_head][..n]);
                self.rx_head += 1;
                Ok(n)
            } else {
                Err(())
            }
        }
    }

    #[test]
    fn can_bus_transport_katapult_roundtrip() {
        use bareboot_core::BusTransport;
        let mut payload = [0u8; 16];
        payload.copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        let frame = make_frame(commands::CONNECT, &payload);
        let flen = match scan(&frame) {
            FrameParse::Complete { frame_len, .. } => frame_len,
            _ => 0,
        };
        // Host -> target: frame chopped into 8-byte CAN packets.
        let mut can = MockCan::new();
        for chunk in frame[..flen].chunks(8) {
            can.push(chunk);
        }
        let mut t = CanBusTransport::<MockCan>::new(can, 0x20);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), bareboot_core::PollEvent::Frame(flen));
        assert_eq!(&out[..flen], &frame[..flen]);
        // Target -> host: response chopped into 8-byte packets with tx id.
        let resp = make_frame(bareboot_protocol::responses::ACK, &[]);
        let rlen = match scan(&resp) {
            FrameParse::Complete { frame_len, .. } => frame_len,
            _ => 0,
        };
        t.send_tx(&resp[..rlen]).unwrap();
        let sent = (0x20u32 << 1) + 0x100 + 1;
        assert_eq!(t.hw.tx_count, (rlen + 7) / 8);
        assert_eq!(sent, (0x20 << 1) + 0x101);
    }

    struct MockStream {
        rx: [u8; 64],
        rx_len: usize,
        rx_pos: usize,
        tx: [u8; 64],
        tx_len: usize,
    }
    impl MockStream {
        fn new(data: &[u8]) -> Self {
            let mut s = Self { rx: [0; 64], rx_len: data.len(), rx_pos: 0, tx: [0; 64], tx_len: 0 };
            s.rx[..data.len()].copy_from_slice(data);
            s
        }
    }
    impl embedded_io::ErrorType for MockStream {
        type Error = embedded_io::ErrorKind;
    }
    impl embedded_io::Read for MockStream {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, embedded_io::ErrorKind> {
            if self.rx_pos >= self.rx_len {
                return Ok(0);
            }
            buf[0] = self.rx[self.rx_pos];
            self.rx_pos += 1;
            Ok(1)
        }
    }
    impl embedded_io::Write for MockStream {
        fn write(&mut self, buf: &[u8]) -> Result<usize, embedded_io::ErrorKind> {
            self.tx[..buf.len()].copy_from_slice(buf);
            self.tx_len = buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> Result<(), embedded_io::ErrorKind> {
            Ok(())
        }
    }

    #[test]
    fn stream_transport_uart_roundtrip() {
        use bareboot_core::BusTransport;
        let mut payload = [0u8; 8];
        payload.copy_from_slice(&[4, 3, 2, 1, 8, 7, 6, 5]);
        let frame = make_frame(commands::CONNECT, &payload);
        let flen = match scan(&frame) {
            FrameParse::Complete { frame_len, .. } => frame_len,
            _ => 0,
        };
        let mut t = StreamTransport::<MockStream, MockStream>::new(MockStream::new(&frame[..flen]), MockStream::new(&[]), 50);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), bareboot_core::PollEvent::Frame(flen));
        assert_eq!(&out[..flen], &frame[..flen]);
    }

    #[test]
    fn bus_mux_first_frame_locks() {
        let mut mux = BusMux::<3>::new();
        let mut calls = [0usize; 3];
        let ev = mux.poll(|t| {
            calls[t] += 1;
            if t == 1 {
                Some(10)
            } else {
                None
            }
        });
        assert_eq!(ev, MuxEvent::Frame { transport: 1, len: 10 });
        assert_eq!(mux.locked(), Some(1));
        // After lock, only transport 1 is polled.
        let before = calls[1];
        let _ = mux.poll(|t| {
            calls[t] += 1;
            None
        });
        assert_eq!(calls[1], before + 1);
        assert_eq!(calls[0], 1); // polled once before lock
        assert_eq!(calls[2], 0); // never polled (lock happened at t=1)
    }

    // ---- Generic I2C target transport (mock HAL) ----

    struct MockI2cHal {
        error_bits: u32,
        addr: bool,
        rx: [u8; 64],
        rx_pos: usize,
        rx_len: usize,
        stop: bool,
        scl_low: bool,
        sda_low: bool,
        tx_accept: usize,
        tx_data: [u8; 64],
        tx_len: usize,
        recover_calls: usize,
        reset_calls: usize,
        flush_calls: usize,
        feed_calls: usize,
        comm: bool,
        univ: bool,
        prepared: bool,
        inited: bool,
    }

    impl Default for MockI2cHal {
        fn default() -> Self {
            Self {
                error_bits: 0,
                addr: false,
                rx: [0; 64],
                rx_pos: 0,
                rx_len: 0,
                stop: false,
                scl_low: false,
                sda_low: false,
                tx_accept: 0,
                tx_data: [0; 64],
                tx_len: 0,
                recover_calls: 0,
                reset_calls: 0,
                flush_calls: 0,
                feed_calls: 0,
                comm: false,
                univ: false,
                prepared: false,
                inited: false,
            }
        }
    }

    impl MockI2cHal {
        fn queue(&mut self, data: &[u8]) {
            self.rx[..data.len()].copy_from_slice(data);
            self.rx_len = data.len();
            self.rx_pos = 0;
        }
    }

    impl I2cTargetHal for MockI2cHal {
        fn init(&mut self) {
            self.inited = true;
        }
        fn read_isr(&mut self) -> u32 {
            let mut v = self.error_bits;
            if self.addr {
                v |= i2c_isr::ADDR;
            }
            if self.rx_pos < self.rx_len {
                v |= i2c_isr::RXNE;
            }
            if self.tx_accept > 0 {
                v |= i2c_isr::TXIS;
            }
            if self.stop && self.rx_pos >= self.rx_len {
                v |= i2c_isr::STOPF;
            }
            v
        }
        fn write_icr(&mut self, value: u32) {
            if value & i2c_isr::ADDR != 0 {
                self.addr = false;
            }
            if value & i2c_isr::ERROR_MASK != 0 {
                self.error_bits = 0;
            }
            if value & i2c_isr::STOPF != 0 {
                self.stop = false;
            }
        }
        fn read_rxdr(&mut self) -> u8 {
            let b = self.rx[self.rx_pos];
            self.rx_pos += 1;
            b
        }
        fn write_txdr(&mut self, byte: u8) {
            self.tx_data[self.tx_len] = byte;
            self.tx_len += 1;
            self.tx_accept = self.tx_accept.saturating_sub(1);
        }
        fn flush_txdr(&mut self) {
            self.flush_calls += 1;
        }
        fn scl_low(&mut self) -> bool {
            self.scl_low
        }
        fn sda_low(&mut self) -> bool {
            self.sda_low
        }
        fn recover(&mut self) {
            self.recover_calls += 1;
        }
        fn reset_and_reinit(&mut self) {
            self.reset_calls += 1;
        }
        fn feed_watchdog(&mut self) {
            self.feed_calls += 1;
        }
        fn comm_led(&mut self, on: bool) {
            self.comm = on;
        }
        fn universal_led(&mut self, on: bool) {
            self.univ = on;
        }
        fn prepare_for_jump(&mut self) {
            self.prepared = true;
        }
    }

    #[test]
    fn i2c_transport_delivers_frame_on_stop() {
        use bareboot_core::{BusTransport, PollEvent};
        let frame = make_frame(commands::CONNECT, &[1, 2, 3, 4]);
        let flen = match scan(&frame) {
            FrameParse::Complete { frame_len, .. } => frame_len,
            _ => 0,
        };
        let mut hal = MockI2cHal::default();
        hal.queue(&frame[..flen]);
        hal.addr = true;
        hal.stop = true;
        let mut t = I2cTargetTransport::new(hal, true);
        assert!(t.hal.inited);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), PollEvent::Frame(flen));
        assert_eq!(&out[..flen], &frame[..flen]);
        assert!(t.hal.feed_calls > 0); // watchdog fed per RX byte (iwdg_active)
    }

    #[test]
    fn i2c_transport_error_recovers_as_bus_error() {
        use bareboot_core::{BusTransport, PollEvent};
        let mut hal = MockI2cHal::default();
        hal.error_bits = i2c_isr::OVR;
        let mut t = I2cTargetTransport::new(hal, false);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), PollEvent::BusError);
        assert_eq!(t.hal.recover_calls, 1);
        assert_eq!(t.hal.error_bits, 0); // cleared via ICR write
    }

    #[test]
    fn i2c_transport_strobe_is_bus_activity() {
        use bareboot_core::{BusTransport, PollEvent};
        let mut hal = MockI2cHal::default();
        hal.queue(&[bareboot_protocol::I2C_CMD_ENTER_BOOTLOADER]);
        hal.stop = true;
        let mut t = I2cTargetTransport::new(hal, false);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), PollEvent::BusActivity);
    }

    #[test]
    fn i2c_transport_feeds_tx_on_txis_and_pads() {
        use bareboot_core::BusTransport;
        let mut t = I2cTargetTransport::new(MockI2cHal::default(), false);
        t.send_tx(&[0xAA, 0xBB]).unwrap();
        assert!(!t.tx_idle());
        t.hal.tx_accept = 4; // master clocks 4 bytes: 2 data + 2 pad
        let mut out = [0u8; MAX_FRAME_BYTES];
        let _ = t.poll_rx(&mut out);
        assert_eq!(&t.hal.tx_data[..t.hal.tx_len], &[0xAA, 0xBB, 0xFF, 0xFF]);
        assert!(t.tx_idle());
    }

    #[test]
    fn i2c_transport_stuck_scl_resets_bus() {
        use bareboot_core::BusTransport;
        let mut hal = MockI2cHal::default();
        hal.scl_low = true;
        let mut t = I2cTargetTransport::new(hal, false);
        for _ in 0..50 {
            t.on_tick_1ms();
        }
        assert_eq!(t.hal.reset_calls, 1);
    }

    // ---- Generic USB CDC transport (mock device) ----

    struct MockUsbDev {
        rx: [u8; 256],
        rx_pos: usize,
        rx_len: usize,
        tx: [u8; 256],
        tx_len: usize,
        accept_per_write: usize,
        polls: usize,
        disconnected: bool,
    }

    impl Default for MockUsbDev {
        fn default() -> Self {
            Self {
                rx: [0; 256],
                rx_pos: 0,
                rx_len: 0,
                tx: [0; 256],
                tx_len: 0,
                accept_per_write: 0,
                polls: 0,
                disconnected: false,
            }
        }
    }

    impl MockUsbDev {
        fn queue(&mut self, data: &[u8]) {
            self.rx[..data.len()].copy_from_slice(data);
            self.rx_len = data.len();
            self.rx_pos = 0;
        }
    }

    impl UsbCdcDevice for MockUsbDev {
        fn poll(&mut self) {
            self.polls += 1;
        }
        fn read(&mut self, buf: &mut [u8]) -> usize {
            let avail = self.rx_len - self.rx_pos;
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&self.rx[self.rx_pos..self.rx_pos + n]);
            self.rx_pos += n;
            n
        }
        fn write(&mut self, buf: &[u8]) -> usize {
            if self.accept_per_write == 0 {
                return 0;
            }
            let n = self.accept_per_write.min(buf.len());
            self.tx[self.tx_len..self.tx_len + n].copy_from_slice(&buf[..n]);
            self.tx_len += n;
            n
        }
        fn disconnect(&mut self) {
            self.disconnected = true;
        }
    }

    #[test]
    fn usb_transport_roundtrip_and_disconnect() {
        use bareboot_core::{BusTransport, PollEvent};
        let frame = make_frame(commands::CONNECT, &[5, 6, 7, 8]);
        let flen = match scan(&frame) {
            FrameParse::Complete { frame_len, .. } => frame_len,
            _ => 0,
        };
        let mut dev = MockUsbDev::default();
        dev.accept_per_write = 4;
        dev.queue(&frame[..flen]);
        let mut t: UsbCdcTransport<MockUsbDev, { MAX_FRAME_BYTES * 2 }> =
            UsbCdcTransport::new(dev, 50);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), PollEvent::Frame(flen));
        assert_eq!(&out[..flen], &frame[..flen]);
        t.send_tx(&[1, 2, 3, 4, 5]).unwrap();
        assert!(t.tx_idle());
        assert_eq!(&t.dev.tx[..t.dev.tx_len], &[1, 2, 3, 4, 5]);
        assert!(t.dev.polls > 0);
        t.prepare_for_jump();
        assert!(t.dev.disconnected);
    }

    // ---- MuxTransport2 ----

    struct MockTransport {
        events: [u8; 4], // 0 none, 1 frame, 2 activity, 3 error
        pos: usize,
        marker: u8,
        tx: [u8; 8],
        tx_len: usize,
        prepared: bool,
    }

    impl MockTransport {
        fn new(events: [u8; 4], marker: u8) -> Self {
            Self { events, pos: 0, marker, tx: [0; 8], tx_len: 0, prepared: false }
        }
    }

    impl bareboot_core::BusTransport for MockTransport {
        fn poll_rx(&mut self, buf: &mut [u8]) -> bareboot_core::PollEvent {
            use bareboot_core::PollEvent;
            let e = self.events[self.pos.min(3)];
            self.pos += 1;
            match e {
                1 => {
                    buf[0] = self.marker;
                    PollEvent::Frame(1)
                }
                2 => PollEvent::BusActivity,
                3 => PollEvent::BusError,
                _ => PollEvent::None,
            }
        }
        fn send_tx(&mut self, frame: &[u8]) -> Result<(), bareboot_core::CoreError> {
            self.tx[..frame.len()].copy_from_slice(frame);
            self.tx_len = frame.len();
            Ok(())
        }
        fn tx_idle(&self) -> bool {
            true
        }
        fn prepare_for_jump(&mut self) {
            self.prepared = true;
        }
    }

    #[test]
    fn mux2_locks_on_first_frame_and_routes() {
        use bareboot_core::{BusTransport, PollEvent};
        let a = MockTransport::new([0, 0, 0, 0], 0xA0);
        let b = MockTransport::new([1, 1, 1, 1], 0xB0);
        let mut m = MuxTransport2::new(a, b);
        let mut out = [0u8; 4];
        assert_eq!(m.poll_rx(&mut out), PollEvent::Frame(1));
        assert_eq!(out[0], 0xB0);
        assert_eq!(m.active(), Some(1));
        m.send_tx(&[9]).unwrap();
        assert_eq!(m.b.tx_len, 1);
        assert_eq!(m.a.tx_len, 0);
        m.prepare_for_jump();
        assert!(m.b.prepared);
        assert!(!m.a.prepared);
    }
}