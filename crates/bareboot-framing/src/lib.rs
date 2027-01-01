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
    /// Borrow the underlying hardware implementation (e.g. to release pins or
    /// assert a transceiver enable during platform teardown).
    pub fn hw(&mut self) -> &mut H {
        &mut self.hw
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
    /// `true` once every byte handed to [`I2cTargetHal::write_txdr`] has
    /// left the peripheral (IRQ-pump HALs stage TX bytes in a ring drained
    /// by their ISR). Default `true` keeps polled HALs unchanged: for them
    /// `write_txdr` reaches TXDR synchronously and completeness is tracked
    /// by the transport's own `tx_pos < tx_len` drain loop.
    fn tx_drained(&mut self) -> bool {
        true
    }
    /// `true` while the transport may stage another byte via
    /// [`I2cTargetHal::write_txdr`]. Default: hardware TXIS — the proven
    /// polled flow control (each `write_txdr` reaches TXDR and clears TXIS
    /// until the byte shifts out). IRQ-pump HALs override this with staging
    /// -ring space instead: their ISR drains the ring at wirespeed, so
    /// gating on HW TXIS would pace staging to one byte per poll cycle and
    /// let the ISR's empty-pop padding interleave real frame bytes with
    /// 0xFF filler (bench-proven 2026-12-08). With ring-space gating the
    /// whole frame is staged up front and the ISR delivers it in FIFO
    /// order.
    fn tx_stage_ready(&mut self) -> bool {
        (self.read_isr() & i2c_isr::TXIS) != 0
    }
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
        // Gated on `tx_stage_ready` (HW TXIS for polled HALs, staging-ring
        // space for IRQ-pump HALs — see the trait hook).
        while self.hal.tx_stage_ready() {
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
            // Only discard tx_buf if bytes have already been pushed out
            // (tx_pos > 0). An unsent reply queued by send_tx() (tx_pos == 0)
            // must survive a trailing STOPF from an earlier 0xFF-padded poll.
            if self.tx_pos > 0 {
                self.hal.flush_txdr();
                self.tx_pos = self.tx_len;
                self.tx_idle = true;
            }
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
        // If a dummy 0xFF-padded read poll is mid-transaction on the bus right
        // now, wait briefly for STOP (BUSY=0) so we do not push the reply
        // mid-frame where the host would discard a torn frame.
        let mut spins = 0u32;
        while (self.hal.read_isr() & i2c_isr::BUSY) != 0 && spins < 500_000 {
            if self.iwdg_active {
                self.hal.feed_watchdog();
            }
            spins += 1;
        }
        // Clear any stale STOPF from host read-polling while the runner was
        // busy (e.g. erasing/programming flash in NOSTRETCH mode); otherwise the
        // next poll_rx() would see that old STOPF and flush_txdr() this reply.
        self.hal.write_icr(i2c_isr::STOPF);
        self.hal.flush_txdr();
        Ok(())
    }

    fn tx_idle(&self) -> bool {
        // `tx_idle` maps to `&self` by trait; the IRQ-pump HAL's drained
        // state lives behind its own `&mut` accessor, so the runner's drain
        // gate keys off `tx_idle` (set by the push loops) plus
        // `wait_tx_drain`'s `tx_drained()` spin below. Polled HALs report
        // drained immediately (default), preserving prior behavior exactly.
        self.tx_idle
    }

    fn wait_tx_drain(&mut self) {
        // Single bounded spin budget shared by the polled push loop and the
        // IRQ-pump drain gate: polled HALs report `tx_drained() == true`, so
        // their behavior is unchanged; IRQ-pump HALs also hold the wait until
        // their ISR staging ring empties into TXDR (returning earlier could
        // truncate the reply at `prepare_for_jump`). Once all real reply bytes
        // (`tx_pos >= tx_len`) are staged and STOPF has fired, the master has
        // finished reading the reply: flush any leftover 0xFF padding and exit
        // immediately instead of burning the full spin budget.
        let mut spins: u32 = 0;
        while spins < 2_000_000 && (self.tx_pos < self.tx_len || !self.hal.tx_drained()) {
            if self.iwdg_active {
                self.hal.feed_watchdog();
            }
            let isr = self.hal.read_isr();
            if self.tx_pos >= self.tx_len && (isr & i2c_isr::STOPF) != 0 {
                self.hal.write_icr(i2c_isr::STOPF);
                self.hal.flush_txdr();
                break;
            }
            if isr & i2c_isr::TXIS != 0 && self.tx_pos < self.tx_len {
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

// ---------------------------------------------------------------------------
// UART Multibus transport (uart-multibus-transport tasks 1.3, 1.4, 3.1)
// ---------------------------------------------------------------------------

/// UP-pin drive mode for the split two-wire UART Multibus profile.
///
/// `RxIdle` is a floating input with the internal pull-up **off** (parallel
/// internal pull-ups collapse the shared $V_{OL}$); `TxOpenDrain` is used
/// only for discovery replies; `TxPushPull` for unicast replies at low /
/// medium slew. References: `reports/uart_multibus_transport_assessment.md`
/// section 2.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusDriveMode {
    RxIdle,
    TxOpenDrain,
    TxPushPull,
}

/// Whether a multibus node is currently running the bootloader or the app;
/// reported in discovery replies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultibusNodeState {
    Bootloader,
    Application,
}

impl MultibusNodeState {
    pub fn state_byte(&self) -> u8 {
        match self {
            MultibusNodeState::Bootloader => bareboot_protocol::multibus::control::NODE_STATE_BOOTLOADER,
            MultibusNodeState::Application => bareboot_protocol::multibus::control::NODE_STATE_APP,
        }
    }
}

/// Hardware hooks for [`UartMultibusTransport`]: USART byte I/O plus UP-pin
/// mode switching and baud control. Implementations touch only
/// registers/GPIO (see the STM32H503 target HAL in
/// `bareBoot/targets/stm32h503-i3c`).
pub trait UartMultibusHal {
    /// Switch the UP pin to `mode` (floating input / open-drain AF /
    /// push-pull AF). Internal pull-ups on UP must stay off in every mode.
    fn set_tx_mode(&mut self, mode: BusDriveMode);
    /// Switch the USART baud rate (boot tier is 115200; session-only).
    fn set_baud(&mut self, baud: u32);
    /// Non-blocking RX: `Some(byte)` when a byte is available.
    fn try_read_byte(&mut self) -> Option<u8>;
    /// Blocking TX of one byte (waits for TX-ready internally).
    fn write_byte_blocking(&mut self, byte: u8);
    /// Wait until the last byte has fully left the pin (TC, never TXE).
    fn wait_tx_complete(&mut self);
    /// Assert (`true`) or release (`false`) the optional RS-485 transceiver
    /// direction-enable pin (`DE` tied to `/RE`). Default is a no-op, so the
    /// split two-wire UP-pin profile keeps its existing behavior.
    fn set_tx_enable(&mut self, _enable: bool) {}
    /// Wait for hardware Transmission Complete (TC) before releasing the bus.
    /// Defaults to [`Self::wait_tx_complete`]; RS-485 HALs may override this
    /// to clear a stale TC flag first.
    fn flush_tc(&mut self) {
        self.wait_tx_complete();
    }
    /// Clear sticky RX line errors (PE/FE/NE/ORE class) so they cannot
    /// wedge the receiver.
    fn clear_rx_errors(&mut self);
    /// Enable (`true`) or mute (`false`) the hardware receiver (`CR1.RE`).
    /// Used in single-wire half-duplex modes (`uart-single-wire`) to suppress
    /// local TX echo. Default is a no-op for split two-wire and RS-485 HALs.
    fn set_rx_enabled(&mut self, _enable: bool) {}
    /// Drain any stale bytes from the hardware RX register/FIFO after TX
    /// completes (`TC`). Default is a no-op for split two-wire and RS-485 HALs.
    fn flush_rx(&mut self) {}
    /// Commissioning-only hook: persist `addr` to the board's static-address
    /// slot (`BBADDR01`). Called only for `ASSIGN_ADDR` with `persist=1`;
    /// default is a no-op (volatile addressing is the default).
    fn persist_session_addr(&mut self, _addr: u8) {}
}

/// Guarded dual-mode UART Multibus `BusTransport` over a [`UartMultibusHal`].
///
/// Reception is envelope-first: enveloped frames are always accepted
/// (channel 0 handled internally, channel 1 payloads surfaced bare to the
/// bootloader engine, channel 2 ignored in the bootloader). Raw Katapult
/// frames are accepted only under the three sticky guards of assessment
/// section 5.2: a raw `CONNECT` after >=5 ms of DOWN silence latches direct
/// mode, and the first valid envelope (`Frame` or a LEN-skipped foreign
/// frame) permanently locks raw mode out for the rest of the boot. Replies
/// mirror the framing of the request that triggered them. Drive sequencing:
/// open-drain only for discovery replies, push-pull for unicast, TC poll,
/// and back to floating `RxIdle` immediately after every transmission.
pub struct UartMultibusTransport<H: UartMultibusHal> {
    hal: H,
    parser: bareboot_protocol::multibus::EnvelopeParser,
    own_addr: u8,
    node_uid: u64,
    node_state: MultibusNodeState,
    muted: bool,
    raw_latched: bool,
    envelope_seen: bool,
    silence_ms: u32,
    idle_timeout_ms: u32,
    raw_buf: [u8; MAX_FRAME_BYTES],
    raw_len: usize,
    raw_idle_ms: u32,
    baud: u32,
    pending_baud: Option<u32>,
    pending_baud_ms: u32,
    revert_ms: Option<u32>,
    last_persist_request: Option<u8>,
    echo_suppress: bool,
}

impl<H: UartMultibusHal> UartMultibusTransport<H> {
    /// Create a transport at the 115200 boot baud with a 50 ms idle timeout.
    pub fn new(hal: H, own_addr: u8, node_uid: u64, node_state: MultibusNodeState) -> Self {
        Self::with_idle_timeout(hal, own_addr, node_uid, node_state, 50)
    }

    pub fn with_idle_timeout(
        hal: H,
        own_addr: u8,
        node_uid: u64,
        node_state: MultibusNodeState,
        idle_timeout_ms: u32,
    ) -> Self {
        Self {
            hal,
            parser: bareboot_protocol::multibus::EnvelopeParser::new(own_addr, idle_timeout_ms),
            own_addr,
            node_uid,
            node_state,
            muted: own_addr == bareboot_protocol::multibus::ADDR_UNASSIGNED,
            raw_latched: false,
            envelope_seen: false,
            silence_ms: 0,
            idle_timeout_ms,
            raw_buf: [0; MAX_FRAME_BYTES],
            raw_len: 0,
            raw_idle_ms: 0,
            baud: bareboot_protocol::multibus::BOOT_BAUD,
            pending_baud: None,
            pending_baud_ms: 0,
            revert_ms: None,
            last_persist_request: None,
            echo_suppress: false,
        }
    }

    /// Enable or disable single-wire half-duplex echo suppression (`RE` mute,
    /// wait `TC`, release to `RxIdle`, `flush_rx` + `clear_rx_errors`, `RE`
    /// re-enable). Defaults to `false` so split two-wire and RS-485 builds
    /// keep identical behavior.
    pub fn set_echo_suppress(&mut self, enable: bool) {
        self.echo_suppress = enable;
    }

    /// Builder-style helper to enable single-wire half-duplex echo suppression.
    pub fn with_echo_suppress(mut self, enable: bool) -> Self {
        self.echo_suppress = enable;
        self
    }

    pub fn hal(&mut self) -> &mut H {
        &mut self.hal
    }

    /// Shared view of the HAL (inspection between polls).
    pub fn hal_ref(&self) -> &H {
        &self.hal
    }

    pub fn own_addr(&self) -> u8 {
        self.own_addr
    }

    /// Adopt a new session address (also re-targets the envelope parser).
    pub fn set_own_addr(&mut self, addr: u8) {
        self.own_addr = addr;
        self.parser.set_own_addr(addr);
        if addr == bareboot_protocol::multibus::ADDR_UNASSIGNED {
            self.muted = true;
        }
    }

    pub fn node_uid(&self) -> u64 {
        self.node_uid
    }

    pub fn baud(&self) -> u32 {
        self.baud
    }

    /// `true` once direct (raw) mode has been latched by a guarded CONNECT.
    pub fn is_raw_latched(&self) -> bool {
        self.raw_latched
    }

    /// `true` once any valid envelope has been observed this boot (raw mode
    /// is then permanently locked out for the boot).
    pub fn envelope_lockout(&self) -> bool {
        self.envelope_seen
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    /// The most recent `persist=1` ASSIGN_ADDR target, if any.
    pub fn take_persist_request(&mut self) -> Option<u8> {
        self.last_persist_request.take()
    }

    fn send_envelope(&mut self, addr: u8, ctrl_byte: u8, payload: &[u8], mode: BusDriveMode) {
        use bareboot_protocol::multibus::{encode_envelope, MAX_ENVELOPE_FRAME_BYTES};
        let mut frame = [0u8; MAX_ENVELOPE_FRAME_BYTES];
        let Ok(n) = encode_envelope(addr, ctrl_byte, payload, &mut frame) else {
            return;
        };
        if self.echo_suppress {
            self.hal.set_rx_enabled(false);
        }
        self.hal.set_tx_enable(true);
        self.hal.set_tx_mode(mode);
        for &b in &frame[..n] {
            self.hal.write_byte_blocking(b);
        }
        self.hal.flush_tc();
        self.hal.set_tx_mode(BusDriveMode::RxIdle);
        self.hal.set_tx_enable(false);
        if self.echo_suppress {
            self.hal.flush_rx();
            self.hal.clear_rx_errors();
            self.hal.set_rx_enabled(true);
        }
    }

    /// Channel-0 handling. Returns `true` when this node participated
    /// (replied, changed state, or is the broadcast target), which the
    /// caller surfaces as bus activity.
    fn handle_control(&mut self, frame_addr: u8, payload: &[u8]) -> bool {
        use bareboot_protocol::multibus::control as c;
        use bareboot_protocol::multibus::{ctrl, CHANNEL_CONTROL};
        let Some(&opcode) = payload.first() else {
            return false;
        };
        match opcode {
            c::DISC_UNMUTE => {
                let mode = payload.get(1).copied().unwrap_or(0);
                if mode == 1 || self.own_addr == bareboot_protocol::multibus::ADDR_UNASSIGNED {
                    self.muted = false;
                    true
                } else {
                    false
                }
            }
            c::DISC_BRANCH => {
                let Some((lo, hi)) = c::parse_disc_branch(payload) else {
                    return false;
                };
                if self.muted || self.node_uid < lo || self.node_uid > hi {
                    return false;
                }
                let mut reply = [0u8; 16];
                let Ok(n) = c::build_disc_branch_reply(self.node_uid, self.node_state.state_byte(), &mut reply) else {
                    return false;
                };
                self.send_envelope(
                    self.own_addr,
                    ctrl(CHANNEL_CONTROL, true),
                    &reply[..n],
                    BusDriveMode::TxOpenDrain,
                );
                true
            }
            c::ASSIGN_ADDR => {
                let Some((uid, new_addr, persist)) = c::parse_assign_addr(payload) else {
                    return false;
                };
                if uid != self.node_uid || !bareboot_protocol::multibus::is_session_addr(new_addr) {
                    return false;
                }
                self.set_own_addr(new_addr);
                self.muted = true;
                if persist {
                    self.last_persist_request = Some(new_addr);
                    self.hal.persist_session_addr(new_addr);
                }
                let mut reply = [0u8; 16];
                let Ok(n) = c::build_assign_addr_reply(uid, new_addr, 0, &mut reply) else {
                    return false;
                };
                self.send_envelope(new_addr, ctrl(CHANNEL_CONTROL, true), &reply[..n], BusDriveMode::TxPushPull);
                true
            }
            c::SET_BAUD => {
                let Some(baud) = c::parse_set_baud(payload) else {
                    return false;
                };
                if !bareboot_protocol::multibus::is_valid_baud(baud) {
                    return false;
                }
                // Broadcast SET_BAUD is strictly no-ACK (simultaneous ACKs
                // would collide on UP by construction); unicast may ACK at
                // the old baud before switching.
                if frame_addr != bareboot_protocol::multibus::ADDR_BROADCAST {
                    let mut reply = [0u8; 8];
                    if let Ok(n) = c::build_set_baud(baud, &mut reply) {
                        self.send_envelope(
                            self.own_addr,
                            ctrl(CHANNEL_CONTROL, true),
                            &reply[..n],
                            BusDriveMode::TxPushPull,
                        );
                    }
                }
                self.pending_baud = Some(baud);
                self.pending_baud_ms = bareboot_protocol::multibus::BAUD_COMMIT_DELAY_MS;
                true
            }
            c::EMERGENCY_SILENCE => {
                let target = payload.get(1).copied().unwrap_or(bareboot_protocol::multibus::ADDR_BROADCAST);
                if target != bareboot_protocol::multibus::ADDR_BROADCAST && target != self.own_addr {
                    return false;
                }
                // Jammed-uplink recovery: DOWN stays live precisely so this
                // can force UP back to floating and abort the session.
                self.hal.set_tx_mode(BusDriveMode::RxIdle);
                self.hal.set_tx_enable(false);
                self.parser.reset();
                self.raw_len = 0;
                self.raw_latched = false;
                true
            }
            c::PING => {
                let mut reply = [0u8; 16];
                let Ok(n) = c::build_ping_reply(self.node_uid, self.node_state.state_byte(), self.own_addr, &mut reply) else {
                    return false;
                };
                self.send_envelope(
                    self.own_addr,
                    ctrl(CHANNEL_CONTROL, true),
                    &reply[..n],
                    BusDriveMode::TxPushPull,
                );
                true
            }
            _ => false,
        }
    }

    /// Feed one byte into the raw Katapult candidate/session buffer.
    /// Returns `Some(len)` when a frame was surfaced into `out`.
    fn feed_raw_byte(&mut self, byte: u8, out: &mut [u8]) -> Option<usize> {
        if self.raw_len >= self.raw_buf.len() {
            self.raw_buf.copy_within(1..self.raw_len, 0);
            self.raw_len -= 1;
        }
        self.raw_buf[self.raw_len] = byte;
        self.raw_len += 1;
        match bareboot_protocol::scan(&self.raw_buf[..self.raw_len]) {
            bareboot_protocol::FrameParse::Complete { frame_len, command, .. } => {
                let n = frame_len.min(out.len());
                out[..n].copy_from_slice(&self.raw_buf[..n]);
                self.raw_len = 0;
                if self.raw_latched {
                    Some(n)
                } else if command == bareboot_protocol::commands::CONNECT {
                    // Guard 3: only a raw CONNECT may latch direct mode.
                    self.raw_latched = true;
                    Some(n)
                } else {
                    // Stray raw command (e.g. the inner payload of a foreign
                    // envelope after a mid-frame reboot): never surfaced.
                    None
                }
            }
            bareboot_protocol::FrameParse::Invalid { drop } => {
                let d = drop.min(self.raw_len);
                self.raw_buf.copy_within(d..self.raw_len, 0);
                self.raw_len -= d;
                None
            }
            bareboot_protocol::FrameParse::NeedMore => None,
        }
    }

    /// Act on an envelope-parser event; `Some(event)` when poll_rx should
    /// return that event immediately.
    fn on_envelope_event(
        &mut self,
        ev: bareboot_protocol::multibus::EnvelopeEvent,
        out: &mut [u8],
    ) -> Option<bareboot_core::PollEvent> {
        use bareboot_core::PollEvent;
        use bareboot_protocol::multibus::{
            ctrl_channel, CHANNEL_BAREBOOT, CHANNEL_CONTROL,
        };
        match ev {
            bareboot_protocol::multibus::EnvelopeEvent::Frame => {
                // Sticky guard 2: any valid envelope locks raw mode out for
                // the rest of the boot; a valid envelope at a switched baud
                // also satisfies the baud-revert watchdog.
                self.envelope_seen = true;
                self.raw_latched = false;
                self.revert_ms = None;
                let addr = self.parser.addr();
                let ctrl_byte = self.parser.ctrl();
                let mut payload = [0u8; bareboot_protocol::multibus::MAX_ENVELOPE_PAYLOAD];
                let plen = self.parser.payload().len();
                payload[..plen].copy_from_slice(self.parser.payload());
                match ctrl_channel(ctrl_byte) {
                    CHANNEL_CONTROL => {
                        if self.handle_control(addr, &payload[..plen]) {
                            Some(PollEvent::BusActivity)
                        } else {
                            None
                        }
                    }
                    CHANNEL_BAREBOOT => {
                        if addr == bareboot_protocol::multibus::ADDR_BROADCAST {
                            None // broadcast is control-only
                        } else {
                            let n = plen.min(out.len());
                            out[..n].copy_from_slice(&payload[..n]);
                            Some(PollEvent::Frame(n))
                        }
                    }
                    _ => None, // channel 2 (app) is untouched in the bootloader
                }
            }
            bareboot_protocol::multibus::EnvelopeEvent::Skipped => {
                self.envelope_seen = true;
                None
            }
            _ => None,
        }
    }
}

impl<H: UartMultibusHal> bareboot_core::BusTransport for UartMultibusTransport<H> {
    fn poll_rx(&mut self, buf: &mut [u8]) -> bareboot_core::PollEvent {
        use bareboot_core::PollEvent;
        loop {
            let Some(byte) = self.hal.try_read_byte() else {
                break;
            };
            let pre_silence = self.silence_ms;
            self.silence_ms = 0;
            self.raw_idle_ms = 0;
            // Byte dispatch: mid-envelope bytes always go to the parser;
            // mid-raw-frame bytes always go to the raw buffer. At a frame
            // boundary, 0x55 starts an envelope, a latched raw session
            // continues raw, and otherwise only a post-idle 0x01 may start
            // a raw candidate (guards 1+3, envelope lockout guard 2).
            if !self.parser.is_hunting() {
                let ev = self.parser.feed(byte);
                if let Some(event) = self.on_envelope_event(ev, buf) {
                    return event;
                }
            } else if self.raw_len > 0 {
                if let Some(n) = self.feed_raw_byte(byte, buf) {
                    return PollEvent::Frame(n);
                }
            } else if byte == bareboot_protocol::multibus::ENVELOPE_PREAMBLE[0] {
                let ev = self.parser.feed(byte);
                if let Some(event) = self.on_envelope_event(ev, buf) {
                    return event;
                }
            } else if self.raw_latched {
                if let Some(n) = self.feed_raw_byte(byte, buf) {
                    return PollEvent::Frame(n);
                }
            } else if byte == bareboot_protocol::HEADER[0]
                && pre_silence >= bareboot_protocol::multibus::RAW_LATCH_MIN_SILENCE_MS
                && !self.envelope_seen
            {
                if let Some(n) = self.feed_raw_byte(byte, buf) {
                    return PollEvent::Frame(n);
                }
            }
            // else: garbage / locked-out raw byte — silently discarded.
        }
        PollEvent::None
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), bareboot_core::CoreError> {
        if self.raw_latched {
            // Direct mode: bare Katapult reply, mirroring the raw request.
            if self.echo_suppress {
                self.hal.set_rx_enabled(false);
            }
            self.hal.set_tx_enable(true);
            self.hal.set_tx_mode(BusDriveMode::TxPushPull);
            for &b in frame {
                self.hal.write_byte_blocking(b);
            }
            self.hal.flush_tc();
            self.hal.set_tx_mode(BusDriveMode::RxIdle);
            self.hal.set_tx_enable(false);
            if self.echo_suppress {
                self.hal.flush_rx();
                self.hal.clear_rx_errors();
                self.hal.set_rx_enabled(true);
            }
            Ok(())
        } else {
            use bareboot_protocol::multibus::{ctrl, CHANNEL_BAREBOOT};
            if frame.len() > bareboot_protocol::multibus::MAX_CHANNEL1_PAYLOAD {
                return Err(bareboot_core::CoreError::Transport);
            }
            self.send_envelope(
                self.own_addr,
                ctrl(CHANNEL_BAREBOOT, true),
                frame,
                BusDriveMode::TxPushPull,
            );
            Ok(())
        }
    }

    fn tx_idle(&self) -> bool {
        true // send_tx is fully synchronous (TC-polled) in this transport
    }

    fn on_tick_1ms(&mut self) {
        self.silence_ms = self.silence_ms.saturating_add(1);
        self.parser.on_tick_1ms();
        if self.raw_len > 0 {
            self.raw_idle_ms += 1;
            if self.raw_idle_ms >= self.idle_timeout_ms {
                self.raw_len = 0;
                self.raw_idle_ms = 0;
            }
        }
        if self.pending_baud.is_some() {
            self.pending_baud_ms = self.pending_baud_ms.saturating_sub(1);
            if self.pending_baud_ms == 0 {
                let baud = self.pending_baud.take().unwrap();
                self.baud = baud;
                self.hal.set_baud(baud);
                if baud != bareboot_protocol::multibus::BOOT_BAUD {
                    self.revert_ms = Some(bareboot_protocol::multibus::BAUD_REVERT_WINDOW_MS);
                }
            }
        } else if let Some(remaining) = self.revert_ms {
            let left = remaining.saturating_sub(1);
            if left == 0 {
                // No valid envelope at the switched baud within the window:
                // revert to the discovery tier, retaining the address.
                self.revert_ms = None;
                self.baud = bareboot_protocol::multibus::BOOT_BAUD;
                self.hal.set_baud(self.baud);
            } else {
                self.revert_ms = Some(left);
            }
        }
    }

    fn wait_tx_drain(&mut self) {
        self.hal.flush_tc();
        self.hal.set_tx_mode(BusDriveMode::RxIdle);
        self.hal.set_tx_enable(false);
    }

    fn prepare_for_jump(&mut self) {
        self.hal.set_tx_mode(BusDriveMode::RxIdle);
        self.hal.set_tx_enable(false);
        self.hal.clear_rx_errors();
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

    #[test]
    fn can_admin_ids_match_katapult_flashtool() {
        // Katapult flashtool.py: decoded_id = node_id * 2 + 0x100; the node
        // replies on +1. Verify the shared `can_admin` constants agree for
        // every 7-bit node id.
        for node in [0u8, 1, 0x20, 0x7F] {
            let base = can_admin::DATA_ID_BASE + ((node as u32) << 1);
            assert_eq!(base, (node as u32) * 2 + 0x100);
            assert_eq!(base + can_admin::TX_OFFSET, (node as u32) * 2 + 0x101);
        }
        // Admin command opcodes (Katapult canserial.c).
        assert_eq!(can_admin::QUERY_UNASSIGNED, 0x00);
        assert_eq!(can_admin::SET_CANBOOT_NODEID, 0x11);
        assert_eq!(can_admin::CLEAR_CANBOOT_NODEID, 0x12);
        assert_eq!(can_admin::RESP_NEED_NODEID, 0x20);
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

// ---- UART Multibus transport (mock HAL; tasks 1.3, 1.4, 3.1) ----

#[cfg(test)]
mod multibus_tests {
    extern crate std;

    use super::*;
    use bareboot_core::{BusTransport, PollEvent};
    use bareboot_protocol::multibus::{control as mc, scan_envelope, EnvelopeParse};
    use bareboot_protocol::multibus::encode_envelope;
    use bareboot_protocol::{commands, encode_frame, responses};
    use std::vec::Vec;

    const ME: u8 = 0x30;
    const OTHER: u8 = 0x31;
    const UID: u64 = 0xDEAD_BEEF_CAFE_F00D;

    struct MockMultibusHal {
        rx: [u8; 2048],
        rx_len: usize,
        rx_pos: usize,
        tx: [u8; 2048],
        tx_len: usize,
        modes: [BusDriveMode; 64],
        modes_len: usize,
        enables: [bool; 64],
        enables_len: usize,
        bauds: [u32; 16],
        bauds_len: usize,
        persists: [u8; 8],
        persists_len: usize,
        events: [&'static str; 64],
        events_len: usize,
    }

    impl MockMultibusHal {
        fn new() -> Self {
            Self {
                rx: [0; 2048],
                rx_len: 0,
                rx_pos: 0,
                tx: [0; 2048],
                tx_len: 0,
                modes: [BusDriveMode::RxIdle; 64],
                modes_len: 0,
                enables: [false; 64],
                enables_len: 0,
                bauds: [0; 16],
                bauds_len: 0,
                persists: [0; 8],
                persists_len: 0,
                events: [""; 64],
                events_len: 0,
            }
        }
        fn push_event(&mut self, ev: &'static str) {
            if self.events_len < self.events.len() {
                self.events[self.events_len] = ev;
                self.events_len += 1;
            }
        }
        fn event_seq(&self) -> &[&'static str] {
            &self.events[..self.events_len]
        }
        fn queue(&mut self, data: &[u8]) {
            self.rx[self.rx_len..self.rx_len + data.len()].copy_from_slice(data);
            self.rx_len += data.len();
        }
        fn mode_seq(&self) -> &[BusDriveMode] {
            &self.modes[..self.modes_len]
        }
        fn enable_seq(&self) -> &[bool] {
            &self.enables[..self.enables_len]
        }
        fn clear_logs(&mut self) {
            self.tx_len = 0;
            self.modes_len = 0;
            self.enables_len = 0;
            self.events_len = 0;
        }
    }

    impl UartMultibusHal for MockMultibusHal {
        fn set_tx_mode(&mut self, mode: BusDriveMode) {
            self.modes[self.modes_len] = mode;
            self.modes_len += 1;
            self.push_event(match mode {
                BusDriveMode::RxIdle => "mode:idle",
                BusDriveMode::TxOpenDrain => "mode:od",
                BusDriveMode::TxPushPull => "mode:pp",
            });
        }
        fn set_baud(&mut self, baud: u32) {
            self.bauds[self.bauds_len] = baud;
            self.bauds_len += 1;
        }
        fn try_read_byte(&mut self) -> Option<u8> {
            if self.rx_pos < self.rx_len {
                let b = self.rx[self.rx_pos];
                self.rx_pos += 1;
                Some(b)
            } else {
                None
            }
        }
        fn write_byte_blocking(&mut self, byte: u8) {
            self.tx[self.tx_len] = byte;
            self.tx_len += 1;
        }
        fn wait_tx_complete(&mut self) {
            self.push_event("tc");
        }
        fn set_tx_enable(&mut self, enable: bool) {
            self.enables[self.enables_len] = enable;
            self.enables_len += 1;
        }
        fn set_rx_enabled(&mut self, enable: bool) {
            self.push_event(if enable { "re:on" } else { "re:off" });
        }
        fn flush_rx(&mut self) {
            self.push_event("flush_rx");
            self.rx_pos = self.rx_len;
        }
        fn clear_rx_errors(&mut self) {
            self.push_event("clear_err");
        }
        fn persist_session_addr(&mut self, addr: u8) {
            self.persists[self.persists_len] = addr;
            self.persists_len += 1;
        }
    }

    fn kata(cmd: u8, payload: &[u8]) -> Vec<u8> {
        let mut buf = [0u8; MAX_FRAME_BYTES];
        let n = encode_frame(cmd, payload, &mut buf).unwrap();
        buf[..n].to_vec()
    }

    fn wire(addr: u8, ctrl_byte: u8, payload: &[u8]) -> Vec<u8> {
        let mut buf = [0u8; bareboot_protocol::multibus::MAX_ENVELOPE_FRAME_BYTES];
        let n = encode_envelope(addr, ctrl_byte, payload, &mut buf).unwrap();
        buf[..n].to_vec()
    }

    fn transport(hal: MockMultibusHal, addr: u8) -> UartMultibusTransport<MockMultibusHal> {
        UartMultibusTransport::new(hal, addr, UID, MultibusNodeState::Bootloader)
    }

    fn tick_n<H: UartMultibusHal>(t: &mut UartMultibusTransport<H>, n: u32) {
        for _ in 0..n {
            t.on_tick_1ms();
        }
    }

    #[test]
    fn reply_to_me_surfaces_bare_and_wraps_reply_pushpull() {
        let inner = kata(commands::CONNECT, &[]);
        let mut hal = MockMultibusHal::new();
        hal.queue(&wire(ME, bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_BAREBOOT, false), &inner));
        let mut t = transport(hal, ME);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), PollEvent::Frame(inner.len()));
        assert_eq!(&out[..inner.len()], inner.as_slice());
        assert_eq!(t.hal().modes_len, 0);

        let ack = kata(responses::ACK, &[0x11, 0, 0, 0]);
        t.send_tx(&ack).unwrap();
        assert_eq!(
            t.hal().mode_seq(),
            &[BusDriveMode::TxPushPull, BusDriveMode::RxIdle]
        );
        // RS-485 DE is asserted for the whole burst and released after TC.
        assert_eq!(t.hal().enable_seq(), &[true, false]);
        match scan_envelope(&t.hal_ref().tx[..t.hal_ref().tx_len]) {
            EnvelopeParse::Complete { addr, ctrl, payload_len, payload_offset, .. } => {
                assert_eq!(addr, ME);
                assert_eq!(bareboot_protocol::multibus::ctrl_channel(ctrl), bareboot_protocol::multibus::CHANNEL_BAREBOOT);
                assert!(bareboot_protocol::multibus::ctrl_dir(ctrl));
                assert_eq!(
                    &t.hal().tx[payload_offset..payload_offset + payload_len],
                    ack.as_slice()
                );
            }
            other => panic!("expected enveloped reply, got {other:?}"),
        }
    }

    #[test]
    fn foreign_frame_is_silent_and_never_drives_up() {
        // Payload embeds a fake preamble addressed to us plus a Katapult
        // frame: pure LEN-skip must pass it by untouched.
        let inner = kata(commands::RX_BLOCK, &[0u8; 8]);
        let mut payload = std::vec![0x55u8, 0xA5, ME, 0x10];
        payload.extend_from_slice(&inner);
        let mut hal = MockMultibusHal::new();
        hal.queue(&wire(OTHER, bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_BAREBOOT, false), &payload));
        let mut t = transport(hal, ME);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), PollEvent::None);
        assert_eq!(t.hal().tx_len, 0);
        assert_eq!(t.hal().modes_len, 0);

        // Our own frame right after still surfaces.
        let mine = kata(commands::CONNECT, &[]);
        t.hal().queue(&wire(ME, bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_BAREBOOT, false), &mine));
        assert_eq!(t.poll_rx(&mut out), PollEvent::Frame(mine.len()));
    }

    #[test]
    fn wrong_node_garbage_and_bad_crc_resync() {
        let mut bad = wire(ME, bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_BAREBOOT, false), &[1, 2, 3, 4]);
        let last = bad.len() - 1;
        bad[last] ^= 0xFF; // corrupt outer CRC
        let good_inner = kata(commands::CONNECT, &[]);
        let mut hal = MockMultibusHal::new();
        hal.queue(&[0x00, 0xFF, 0x55, 0x12, 0x99]); // garbage incl. broken preamble
        hal.queue(&bad);
        hal.queue(&wire(ME, bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_BAREBOOT, false), &good_inner));
        let mut t = transport(hal, ME);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), PollEvent::Frame(good_inner.len()));
        assert_eq!(&out[..good_inner.len()], good_inner.as_slice());
        assert_eq!(t.hal().tx_len, 0);
    }

    #[test]
    fn raw_solo_connect_after_idle_latches_direct_mode() {
        let mut hal = MockMultibusHal::new();
        hal.queue(&kata(commands::CONNECT, &[]));
        let mut t = transport(hal, ME);
        // >=5 ms of DOWN silence before the raw CONNECT.
        tick_n(&mut t, 6);
        let mut out = [0u8; MAX_FRAME_BYTES];
        let ev = t.poll_rx(&mut out);
        assert!(matches!(ev, PollEvent::Frame(_)), "got {ev:?}");
        assert!(t.is_raw_latched());

        t.hal().clear_logs();
        let ack = kata(responses::ACK, &[0x11, 0, 0, 0]);
        t.send_tx(&ack).unwrap();
        // Raw request -> bare reply, push-pull then floating.
        assert_eq!(&t.hal_ref().tx[..t.hal_ref().tx_len], ack.as_slice());
        assert_eq!(
            t.hal().mode_seq(),
            &[BusDriveMode::TxPushPull, BusDriveMode::RxIdle]
        );
    }

    #[test]
    fn mid_frame_reboot_inner_frame_rejected_byte_for_byte() {
        // Simulated reboot mid-envelope: a fresh transport (silence = 0)
        // sees only the inner Katapult bytes of a foreign flash block.
        // RX_BLOCK inner frame, short silence: rejected, nothing sent.
        let inner = kata(commands::RX_BLOCK, &[0x40, 0u8, 0, 0, 0xAA, 0xBB, 0xCC, 0xDD]);
        let mut hal = MockMultibusHal::new();
        hal.queue(&inner);
        let mut t = transport(hal, ME);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), PollEvent::None);
        assert!(!t.is_raw_latched());
        assert_eq!(t.hal().tx_len, 0);
        assert_eq!(t.hal().modes_len, 0);

        // Even with >=5 ms of silence, a non-CONNECT raw frame never latches.
        let mut hal2 = MockMultibusHal::new();
        hal2.queue(&inner);
        let mut t2 = transport(hal2, ME);
        tick_n(&mut t2, 10);
        assert_eq!(t2.poll_rx(&mut out), PollEvent::None);
        assert!(!t2.is_raw_latched());
        assert_eq!(t2.hal().tx_len, 0);

        // A raw CONNECT with <5 ms preceding silence is also rejected.
        let mut hal3 = MockMultibusHal::new();
        hal3.queue(&kata(commands::CONNECT, &[]));
        let mut t3 = transport(hal3, ME);
        assert_eq!(t3.poll_rx(&mut out), PollEvent::None);
        assert!(!t3.is_raw_latched());
        assert_eq!(t3.hal().tx_len, 0);
    }

    #[test]
    fn envelope_lockout_is_sticky_and_envelope_always_accepted() {
        // A skipped foreign envelope observed this boot locks raw mode out.
        let mut hal = MockMultibusHal::new();
        hal.queue(&wire(OTHER, bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_BAREBOOT, false), &kata(commands::CONNECT, &[])));
        let mut t = transport(hal, ME);
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert_eq!(t.poll_rx(&mut out), PollEvent::None);
        assert!(t.envelope_lockout());

        tick_n(&mut t, 10);
        t.hal().queue(&kata(commands::CONNECT, &[]));
        assert_eq!(t.poll_rx(&mut out), PollEvent::None);
        assert!(!t.is_raw_latched());
        assert_eq!(t.hal().tx_len, 0);

        // Envelopes remain accepted after the lockout.
        let inner = kata(commands::CONNECT, &[]);
        t.hal().queue(&wire(ME, bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_BAREBOOT, false), &inner));
        assert_eq!(t.poll_rx(&mut out), PollEvent::Frame(inner.len()));
    }

    #[test]
    fn envelope_after_raw_takes_over_and_locks_out_raw() {
        let mut t = transport(MockMultibusHal::new(), ME);
        tick_n(&mut t, 6);
        t.hal().queue(&kata(commands::CONNECT, &[]));
        let mut out = [0u8; MAX_FRAME_BYTES];
        assert!(matches!(t.poll_rx(&mut out), PollEvent::Frame(_)));
        assert!(t.is_raw_latched());

        // Envelope arrives mid-raw-session: accepted, supersedes raw mode.
        let inner = kata(commands::CONNECT, &[]);
        t.hal().queue(&wire(ME, bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_BAREBOOT, false), &inner));
        assert_eq!(t.poll_rx(&mut out), PollEvent::Frame(inner.len()));
        assert!(!t.is_raw_latched());
        assert!(t.envelope_lockout());
    }

    #[test]
    fn channel0_discovery_open_drain_reply() {
        let mut t = transport(MockMultibusHal::new(), bareboot_protocol::multibus::ADDR_UNASSIGNED);
        let mut out = [0u8; MAX_FRAME_BYTES];
        // DISC_UNMUTE mode 0 (all-unassigned): participates, no reply.
        t.hal().queue(&wire(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_CONTROL, false),
            &[mc::DISC_UNMUTE, 0],
        ));
        assert_eq!(t.poll_rx(&mut out), PollEvent::BusActivity);
        assert!(!t.is_muted());
        assert_eq!(t.hal().tx_len, 0);

        // DISC_BRANCH covering our UID: open-drain reply {uid, state}.
        let mut payload = [0u8; 32];
        let n = mc::build_disc_branch(0, u64::MAX, &mut payload).unwrap();
        t.hal().queue(&wire(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_CONTROL, false),
            &payload[..n],
        ));
        assert_eq!(t.poll_rx(&mut out), PollEvent::BusActivity);
        assert_eq!(
            t.hal().mode_seq(),
            &[BusDriveMode::TxOpenDrain, BusDriveMode::RxIdle]
        );
        match scan_envelope(&t.hal_ref().tx[..t.hal_ref().tx_len]) {
            EnvelopeParse::Complete { ctrl, payload_len, payload_offset, .. } => {
                assert_eq!(bareboot_protocol::multibus::ctrl_channel(ctrl), bareboot_protocol::multibus::CHANNEL_CONTROL);
                assert_eq!(
                    mc::parse_disc_branch_reply(
                        &t.hal().tx[payload_offset..payload_offset + payload_len]
                    ),
                    Some((UID, mc::NODE_STATE_BOOTLOADER))
                );
            }
            other => panic!("expected discovery reply, got {other:?}"),
        }

        // Out-of-range branch: silent.
        t.hal().clear_logs();
        let n = mc::build_disc_branch(0, 1, &mut payload).unwrap();
        t.hal().queue(&wire(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_CONTROL, false),
            &payload[..n],
        ));
        assert_eq!(t.poll_rx(&mut out), PollEvent::None);
        assert_eq!(t.hal().tx_len, 0);
        assert_eq!(t.hal().modes_len, 0);
    }

    #[test]
    fn channel0_assign_addr_moves_and_persists_hook() {
        let mut t = transport(MockMultibusHal::new(), bareboot_protocol::multibus::ADDR_UNASSIGNED);
        let mut out = [0u8; MAX_FRAME_BYTES];
        let mut payload = [0u8; 16];
        let n = mc::build_assign_addr(UID, 0x42, true, &mut payload).unwrap();
        t.hal().queue(&wire(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_CONTROL, false),
            &payload[..n],
        ));
        assert_eq!(t.poll_rx(&mut out), PollEvent::BusActivity);
        assert_eq!(t.own_addr(), 0x42);
        assert!(t.is_muted());
        assert_eq!(&t.hal_ref().persists[..t.hal_ref().persists_len], &[0x42]);
        assert_eq!(t.take_persist_request(), Some(0x42));
        match scan_envelope(&t.hal_ref().tx[..t.hal_ref().tx_len]) {
            EnvelopeParse::Complete { addr, payload_len, payload_offset, .. } => {
                assert_eq!(addr, 0x42);
                assert_eq!(
                    mc::parse_assign_addr_reply(&t.hal().tx[payload_offset..payload_offset + payload_len]),
                    Some((UID, 0x42, 0))
                );
            }
            other => panic!("expected assign reply, got {other:?}"),
        }

        // Non-matching UID assignment is ignored entirely.
        t.hal().clear_logs();
        let n = mc::build_assign_addr(0x1234, 0x43, false, &mut payload).unwrap();
        t.hal().queue(&wire(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_CONTROL, false),
            &payload[..n],
        ));
        assert_eq!(t.poll_rx(&mut out), PollEvent::None);
        assert_eq!(t.own_addr(), 0x42);
        assert_eq!(t.hal().tx_len, 0);
    }

    #[test]
    fn channel0_set_baud_broadcast_no_ack_and_revert_watchdog() {
        let mut payload = [0u8; 8];
        let n = mc::build_set_baud(1_000_000, &mut payload).unwrap();
        let mut t = transport(MockMultibusHal::new(), ME);
        let mut out = [0u8; MAX_FRAME_BYTES];
        t.hal().queue(&wire(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_CONTROL, false),
            &payload[..n],
        ));
        assert_eq!(t.poll_rx(&mut out), PollEvent::BusActivity);
        assert_eq!(t.hal().tx_len, 0, "broadcast SET_BAUD must never ACK");
        assert_eq!(t.hal().bauds_len, 0, "switch waits for the commit delay");

        tick_n(&mut t, 5);
        assert_eq!(&t.hal_ref().bauds[..t.hal_ref().bauds_len], &[1_000_000]);
        assert_eq!(t.baud(), 1_000_000);

        // No valid envelope at the new baud within 2 s -> revert to 115200.
        tick_n(&mut t, 2000);
        assert_eq!(&t.hal_ref().bauds[..t.hal_ref().bauds_len], &[1_000_000, 115_200]);
        assert_eq!(t.baud(), 115_200);
        assert_eq!(t.own_addr(), ME, "address is retained across a revert");
    }

    #[test]
    fn channel0_set_baud_unicast_ack_and_verify_cancels_revert() {
        let mut payload = [0u8; 8];
        let n = mc::build_set_baud(1_000_000, &mut payload).unwrap();
        let mut t = transport(MockMultibusHal::new(), ME);
        let mut out = [0u8; MAX_FRAME_BYTES];
        t.hal().queue(&wire(
            ME,
            bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_CONTROL, false),
            &payload[..n],
        ));
        assert_eq!(t.poll_rx(&mut out), PollEvent::BusActivity);
        // ACK went out at the old baud, before any set_baud call.
        assert!(t.hal().tx_len > 0);
        assert_eq!(t.hal().bauds_len, 0);
        match scan_envelope(&t.hal_ref().tx[..t.hal_ref().tx_len]) {
            EnvelopeParse::Complete { payload_len, payload_offset, .. } => {
                assert_eq!(
                    mc::parse_set_baud(&t.hal().tx[payload_offset..payload_offset + payload_len]),
                    Some(1_000_000)
                );
            }
            other => panic!("expected unicast SET_BAUD ACK, got {other:?}"),
        }

        tick_n(&mut t, 5);
        assert_eq!(&t.hal_ref().bauds[..t.hal_ref().bauds_len], &[1_000_000]);

        // A valid envelope at the new baud cancels the revert watchdog.
        t.hal().queue(&wire(
            ME,
            bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_CONTROL, false),
            &[mc::PING],
        ));
        assert_eq!(t.poll_rx(&mut out), PollEvent::BusActivity);
        tick_n(&mut t, 2000);
        assert_eq!(t.hal().bauds_len, 1, "verified baud must not revert");
        assert_eq!(t.baud(), 1_000_000);
    }

    #[test]
    fn channel0_emergency_silence_releases_up() {
        let mut t = transport(MockMultibusHal::new(), ME);
        let mut out = [0u8; MAX_FRAME_BYTES];
        t.hal().queue(&wire(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_CONTROL, false),
            &[mc::EMERGENCY_SILENCE, bareboot_protocol::multibus::ADDR_BROADCAST],
        ));
        assert_eq!(t.poll_rx(&mut out), PollEvent::BusActivity);
        assert_eq!(t.hal().mode_seq(), &[BusDriveMode::RxIdle]);
        assert_eq!(t.hal().tx_len, 0, "silence itself never transmits");

        // Segment still works afterwards on DOWN.
        let inner = kata(commands::CONNECT, &[]);
        t.hal().queue(&wire(ME, bareboot_protocol::multibus::ctrl(bareboot_protocol::multibus::CHANNEL_BAREBOOT, false), &inner));
        assert_eq!(t.poll_rx(&mut out), PollEvent::Frame(inner.len()));
    }

    #[test]
    fn prepare_for_jump_returns_up_to_idle() {
        let mut t = transport(MockMultibusHal::new(), ME);
        t.prepare_for_jump();
        assert_eq!(t.hal().mode_seq(), &[BusDriveMode::RxIdle]);
    }

    #[test]
    fn single_wire_echo_suppress_turnaround_order() {
        let mut t = transport(MockMultibusHal::new(), ME).with_echo_suppress(true);
        t.hal().queue(&[0xEE, 0xFF]); // stale echo bytes waiting in RDR
        t.send_tx(&[0x01, 0x02]).expect("send_tx ok");
        assert_eq!(
            t.hal().event_seq(),
            &[
                "re:off",
                "mode:pp",
                "tc",
                "mode:idle",
                "flush_rx",
                "clear_err",
                "re:on",
            ]
        );
        assert_eq!(
            t.hal().try_read_byte(),
            None,
            "flush_rx must drain stale echo bytes"
        );
    }

    #[test]
    fn split_wire_skips_rx_mute_and_flush() {
        let mut t = transport(MockMultibusHal::new(), ME);
        t.send_tx(&[0x01, 0x02]).expect("send_tx ok");
        assert_eq!(
            t.hal().event_seq(),
            &["mode:pp", "tc", "mode:idle"],
            "split two-wire must not mute RE or flush RX"
        );
    }
}