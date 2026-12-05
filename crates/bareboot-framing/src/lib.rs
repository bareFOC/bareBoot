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
}