//! Host-side UART Multibus bus (uart-multibus-transport task 4.1):
//! [`SerialMultibusBus`] wraps a byte transport with the addressed
//! envelope, providing per-node flash sessions over the existing
//! `FlashSession` engine, fixed-window binary-tree discovery scan,
//! address assignment, tiered-baud raise/verify, and UID -> joint binding.
//! The plain `--serial` direct bus is untouched.
//!
//! References: `reports/uart_multibus_transport_assessment.md` sections
//! 3-4 (envelope, RDM-style discovery with fixed listening window,
//! broadcast SET_BAUD no-ACK rule, baud-revert watchdog expectations).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use bareboot_protocol::multibus::control as mc;
use bareboot_protocol::multibus::{
    ctrl, ctrl_channel, encode_envelope, scan_envelope, EnvelopeParse, CHANNEL_BAREBOOT,
    CHANNEL_CONTROL,
};

use crate::error::HostError;
use crate::transport::HostBus;

/// Byte-level transport under the multibus envelope. `SerialBus`
/// implements this on Linux; tests use a virtual segment.
pub trait MultibusByteIo {
    fn write_all(&mut self, data: &[u8]) -> Result<(), HostError>;
    /// Non-blocking read: returns available byte count (0 = none right now).
    fn read_available(&mut self, buf: &mut [u8]) -> Result<usize, HostError>;
    /// Switch the underlying serial baud (115200 boot tier -> 1 Mbps).
    fn set_baud(&mut self, _baud: u32) -> Result<(), HostError> {
        Ok(())
    }
}

/// A discovered multibus node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredNode {
    pub node_uid: u64,
    /// `NODE_STATE_BOOTLOADER` (0) or `NODE_STATE_APP` (1).
    pub state: u8,
    /// Session address, when known/assigned.
    pub addr: Option<u8>,
}

/// Classification of one `DISC_BRANCH` probe inside its fixed window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// Nothing heard: no unmuted node in range.
    Silence,
    /// Exactly one valid reply decoded.
    Reply(DiscoveredNode),
    /// Bytes heard but no valid frame: >=2 open-drain replies collided.
    Collision,
}

/// A decoded channel-0 reply frame.
#[derive(Debug, Clone)]
pub struct ControlReply {
    pub addr: u8,
    pub ctrl: u8,
    pub payload: Vec<u8>,
}

/// Fixed listening window for a discovery probe at `baud`: ~5 ms at the
/// 115200 discovery tier (worst-case app poll latency + packet time +
/// margin), baud-scaled with a 0.5 ms floor.
pub fn discovery_window(baud: u32) -> Duration {
    let baud = baud.max(1200) as u64;
    let micros = (5_000u64 * 115_200 / baud).clamp(500, 10_000);
    Duration::from_micros(micros)
}

/// UART Multibus host bus over any [`MultibusByteIo`] (a `SerialBus` on a
/// real segment). Implements [`HostBus`] with enveloped channel-1 flash
/// sessions addressed to one node (`addr`); replies from any other
/// address are ignored (wrong-node refusal) until the exchange timeout.
pub struct SerialMultibusBus<I: MultibusByteIo> {
    io: I,
    addr: u8,
    baud: u32,
    discovery_window: Duration,
    joint_map: HashMap<u64, String>,
    last_alert_pending: bool,
}

impl<I: MultibusByteIo> SerialMultibusBus<I> {
    pub fn new(io: I, addr: u8, baud: u32) -> Self {
        Self {
            io,
            addr,
            baud,
            discovery_window: discovery_window(baud),
            joint_map: HashMap::new(),
            last_alert_pending: false,
        }
    }

    /// Returns whether the most recently matched reply envelope carried `CTRL_ALERT_PENDING`.
    pub fn last_alert_pending(&self) -> bool {
        self.last_alert_pending
    }

    pub fn with_discovery_window(mut self, window: Duration) -> Self {
        self.discovery_window = window;
        self
    }

    pub fn io(&mut self) -> &mut I {
        &mut self.io
    }

    pub fn into_io(self) -> I {
        self.io
    }

    pub fn addr(&self) -> u8 {
        self.addr
    }

    pub fn set_addr(&mut self, addr: u8) {
        self.addr = addr;
    }

    pub fn baud(&self) -> u32 {
        self.baud
    }

    fn write_envelope(&mut self, addr: u8, ctrl_byte: u8, payload: &[u8]) -> Result<(), HostError> {
        let mut frame = vec![0u8; 6 + payload.len() + 2];
        let n = encode_envelope(addr, ctrl_byte, payload, &mut frame)
            .map_err(|e| HostError(format!("multibus encode: {e:?}")))?;
        frame.truncate(n);
        self.io.write_all(&frame)
    }

    /// Collect every byte arriving within `window` (fixed discovery window:
    /// trailing bytes after a valid reply still reclassify the probe).
    fn read_window(&mut self, window: Duration) -> Vec<u8> {
        let deadline = Instant::now() + window;
        let mut out = Vec::new();
        let mut tmp = [0u8; 512];
        while Instant::now() < deadline {
            match self.io.read_available(&mut tmp) {
                Ok(0) => std::thread::sleep(Duration::from_micros(200)),
                Ok(n) => out.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        out
    }

    /// Send one channel-0 request and wait up to `timeout` for the first
    /// complete envelope reply; `Ok(None)` on timeout (silence).
    pub fn control_exchange(
        &mut self,
        target_addr: u8,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<Option<ControlReply>, HostError> {
        self.write_envelope(target_addr, ctrl(CHANNEL_CONTROL, false), payload)?;
        let deadline = Instant::now() + timeout;
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 512];
        while Instant::now() < deadline {
            match scan_envelope(&buf) {
                EnvelopeParse::Complete {
                    addr,
                    ctrl: c,
                    payload_len,
                    payload_offset,
                    ..
                } => {
                    let reply = ControlReply {
                        addr,
                        ctrl: c,
                        payload: buf[payload_offset..payload_offset + payload_len].to_vec(),
                    };
                    return Ok(Some(reply));
                }
                EnvelopeParse::Invalid { drop } => {
                    let d = drop.min(buf.len());
                    buf.drain(..d);
                }
                EnvelopeParse::NeedMore => {}
            }
            match self.io.read_available(&mut tmp) {
                Ok(0) => std::thread::sleep(Duration::from_micros(200)),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        // Final scan in case the deadline hit exactly on the last bytes.
        match scan_envelope(&buf) {
            EnvelopeParse::Complete {
                addr,
                ctrl: c,
                payload_len,
                payload_offset,
                ..
            } => Ok(Some(ControlReply {
                addr,
                ctrl: c,
                payload: buf[payload_offset..payload_offset + payload_len].to_vec(),
            })),
            _ => Ok(None),
        }
    }

    /// One `DISC_BRANCH` probe over the inclusive UID range, classified
    /// after the full fixed window: silence / one valid reply / collision.
    pub fn probe_branch(&mut self, uid_lo: u64, uid_hi: u64) -> Result<ProbeOutcome, HostError> {
        let mut payload = [0u8; 32];
        let n = mc::build_disc_branch(uid_lo, uid_hi, &mut payload)
            .map_err(|e| HostError(format!("encode DISC_BRANCH: {e:?}")))?;
        self.write_envelope(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            ctrl(CHANNEL_CONTROL, false),
            &payload[..n],
        )?;
        let heard = self.read_window(self.discovery_window);
        if heard.is_empty() {
            return Ok(ProbeOutcome::Silence);
        }
        // Any valid reply inside the window. Trailing garbage after a
        // valid frame still counts as collision evidence (a slow node
        // may have replied into the same window) — handled by the caller
        // contract: bytes beyond the first frame reclassify via scan loop.
        let rest = &heard[..];
        match scan_envelope(rest) {
            EnvelopeParse::Complete {
                frame_len,
                payload_len,
                payload_offset,
                ..
            } => {
                let frame = &rest[payload_offset..payload_offset + payload_len];
                let parsed = mc::parse_disc_branch_reply(frame);
                let trailing = &rest[frame_len..];
                match parsed {
                    Some((uid, state)) if trailing.is_empty() => {
                        Ok(ProbeOutcome::Reply(DiscoveredNode {
                            node_uid: uid,
                            state,
                            addr: None,
                        }))
                    }
                    _ => Ok(ProbeOutcome::Collision),
                }
            }
            _ => Ok(ProbeOutcome::Collision),
        }
    }

    fn discover_range(
        &mut self,
        lo: u64,
        hi: u64,
        found: &mut Vec<DiscoveredNode>,
    ) -> Result<(), HostError> {
        if found.len() >= 64 {
            return Ok(());
        }
        match self.probe_branch(lo, hi)? {
            ProbeOutcome::Silence => Ok(()),
            ProbeOutcome::Reply(node) => {
                if !found.iter().any(|n| n.node_uid == node.node_uid) {
                    found.push(node);
                }
                Ok(())
            }
            ProbeOutcome::Collision => {
                if lo == hi {
                    return Ok(());
                }
                let mid = lo + (hi - lo) / 2;
                self.discover_range(lo, mid, found)?;
                self.discover_range(mid + 1, hi, found)
            }
        }
    }

    /// Full segment scan: `DISC_UNMUTE` (mode 0 = all unassigned, mode 1 =
    /// all nodes) then binary-tree bisection over the 64-bit UID space.
    pub fn scan_segment_mode(&mut self, unmute_mode: u8) -> Result<Vec<DiscoveredNode>, HostError> {
        self.write_envelope(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            ctrl(CHANNEL_CONTROL, false),
            &[mc::DISC_UNMUTE, unmute_mode],
        )?;
        let mut found = Vec::new();
        self.discover_range(0, u64::MAX, &mut found)?;
        Ok(found)
    }

    /// Scan for unassigned nodes (the power-up discovery case).
    pub fn scan_segment(&mut self) -> Result<Vec<DiscoveredNode>, HostError> {
        self.scan_segment_mode(0)
    }

    /// Assign `new_addr` to the node with `node_uid` (broadcast
    /// ASSIGN_ADDR), then verify by unicast PING at the new address.
    pub fn assign_addr(
        &mut self,
        node_uid: u64,
        new_addr: u8,
        persist: bool,
    ) -> Result<DiscoveredNode, HostError> {
        let mut payload = [0u8; 16];
        let n = mc::build_assign_addr(node_uid, new_addr, persist, &mut payload)
            .map_err(|e| HostError(format!("encode ASSIGN_ADDR: {e:?}")))?;
        let reply = self.control_exchange(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            &payload[..n],
            Duration::from_millis(500),
        )?;
        match reply {
            Some(r) => match mc::parse_assign_addr_reply(&r.payload) {
                Some((uid, addr, 0)) if uid == node_uid && addr == new_addr => {}
                _ => return Err(HostError("ASSIGN_ADDR reply mismatch".to_string())),
            },
            None => return Err(HostError("ASSIGN_ADDR: no reply (silent)".to_string())),
        }
        self.ping(new_addr)
    }

    /// Unicast PING: returns the node's identity as seen at `addr`.
    pub fn ping(&mut self, addr: u8) -> Result<DiscoveredNode, HostError> {
        let reply = self.control_exchange(addr, &[mc::PING], Duration::from_millis(500))?;
        match reply {
            Some(r) => match mc::parse_ping_reply(&r.payload) {
                Some((uid, state, node_addr)) => Ok(DiscoveredNode {
                    node_uid: uid,
                    state,
                    addr: Some(if node_addr == 0 { addr } else { node_addr }),
                }),
                None => Err(HostError("PING reply malformed".to_string())),
            },
            None => Err(HostError(format!(
                "PING to 0x{addr:02X}: no reply (wrong node, silent, or baud mismatch)"
            ))),
        }
    }

    /// Broadcast `SET_BAUD`: strictly no-ACK. Waits out the commit delay,
    /// then switches this host's own baud. Verify per node with
    /// [`Self::raise_baud_and_verify`] (or `ping`).
    pub fn set_baud_broadcast(&mut self, baud: u32) -> Result<(), HostError> {
        let mut payload = [0u8; 8];
        let n = mc::build_set_baud(baud, &mut payload)
            .map_err(|e| HostError(format!("encode SET_BAUD: {e:?}")))?;
        self.write_envelope(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            ctrl(CHANNEL_CONTROL, false),
            &payload[..n],
        )?;
        std::thread::sleep(Duration::from_millis(bareboot_protocol::multibus::BAUD_COMMIT_DELAY_MS as u64));
        self.io.set_baud(baud)?;
        self.baud = baud;
        self.discovery_window = discovery_window(baud);
        Ok(())
    }

    /// Unicast `SET_BAUD`: the node ACKs at the old baud first, then both
    /// sides switch after the commit delay.
    pub fn set_baud_unicast(&mut self, addr: u8, baud: u32) -> Result<(), HostError> {
        let mut payload = [0u8; 8];
        let n = mc::build_set_baud(baud, &mut payload)
            .map_err(|e| HostError(format!("encode SET_BAUD: {e:?}")))?;
        let reply = self.control_exchange(addr, &payload[..n], Duration::from_millis(500))?;
        match reply {
            Some(r) if mc::parse_set_baud(&r.payload) == Some(baud) => {}
            _ => return Err(HostError("unicast SET_BAUD: no valid ACK at old baud".to_string())),
        }
        std::thread::sleep(Duration::from_millis(bareboot_protocol::multibus::BAUD_COMMIT_DELAY_MS as u64));
        self.io.set_baud(baud)?;
        self.baud = baud;
        self.discovery_window = discovery_window(baud);
        Ok(())
    }

    /// Broadcast-raise the segment baud and verify every address answers
    /// at the new baud. On failure the caller should drop back to 115200
    /// and re-discover (nodes revert automatically after 2 s).
    pub fn raise_baud_and_verify(
        &mut self,
        baud: u32,
        addrs: &[u8],
    ) -> Result<Vec<DiscoveredNode>, HostError> {
        self.set_baud_broadcast(baud)?;
        let mut out = Vec::new();
        for &addr in addrs {
            out.push(self.ping(addr)?);
        }
        Ok(out)
    }

    /// Broadcast `EMERGENCY_SILENCE` for `addr` (0xFF = all nodes).
    pub fn emergency_silence(&mut self, addr: u8) -> Result<(), HostError> {
        self.write_envelope(
            bareboot_protocol::multibus::ADDR_BROADCAST,
            ctrl(CHANNEL_CONTROL, false),
            &[mc::EMERGENCY_SILENCE, addr],
        )
    }

    /// Bind a discovered UID to a joint name (the host owns this map;
    /// swapped servos rebind by UID without touching other nodes).
    pub fn bind_joint(&mut self, node_uid: u64, joint: impl Into<String>) {
        self.joint_map.insert(node_uid, joint.into());
    }

    pub fn joint_for_uid(&self, node_uid: u64) -> Option<&str> {
        self.joint_map.get(&node_uid).map(|s| s.as_str())
    }

    pub fn uid_for_joint(&self, joint: &str) -> Option<u64> {
        self.joint_map
            .iter()
            .find(|(_, j)| j.as_str() == joint)
            .map(|(uid, _)| *uid)
    }
}

impl<I: MultibusByteIo> SerialMultibusBus<I> {
    /// Fire-and-forget enveloped frame on `channel` to `addr` (host ->
    /// node, DIR=0). Used for broadcast control and raw packet sends.
    pub fn send_channel_frame(
        &mut self,
        channel: u8,
        addr: u8,
        payload: &[u8],
    ) -> Result<(), HostError> {
        self.write_envelope(addr, ctrl(channel, false), payload)
    }

    /// Request/response exchange on an arbitrary envelope `channel`
    /// (1 = bareBoot flash, 2 = app registers): only a DIR=1 reply on the
    /// same channel from exactly `addr` is surfaced; anything else is
    /// ignored until `timeout` (wrong-node refusal applies per channel).
    pub fn exchange_channel(
        &mut self,
        channel: u8,
        addr: u8,
        frame: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, HostError> {
        self.write_envelope(addr, ctrl(channel, false), frame)?;
        let deadline = Instant::now() + timeout;
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 512];
        while Instant::now() < deadline {
            match scan_envelope(&buf) {
                EnvelopeParse::Complete {
                    frame_len,
                    addr: reply_addr,
                    ctrl: c,
                    payload_len,
                    payload_offset,
                } => {
                    let mine = addr == reply_addr
                        && ctrl_channel(c) == channel
                        && bareboot_protocol::multibus::ctrl_dir(c);
                    if mine {
                        self.last_alert_pending = bareboot_protocol::multibus::ctrl_alert(c);
                        return Ok(buf[payload_offset..payload_offset + payload_len].to_vec());
                    }
                    // Wrong-node / foreign reply: never surface it.
                    buf.drain(..frame_len);
                    continue;
                }
                EnvelopeParse::Invalid { drop } => {
                    let d = drop.min(buf.len());
                    buf.drain(..d);
                }
                EnvelopeParse::NeedMore => {}
            }
            match self.io.read_available(&mut tmp) {
                Ok(0) => std::thread::sleep(Duration::from_micros(200)),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        Err(HostError(
            "serial multibus response timeout (wrong node, silent, or baud mismatch)"
                .to_string(),
        ))
    }
}

impl<I: MultibusByteIo> HostBus for SerialMultibusBus<I> {
    fn exchange(&mut self, frame: &[u8], timeout: Duration) -> Result<Vec<u8>, HostError> {
        // Enveloped channel-1 session to our addressed node; the bare
        // Katapult frame inside is byte-identical to the direct bus.
        self.exchange_channel(CHANNEL_BAREBOOT, self.addr, frame, timeout)
    }
}

impl<I: MultibusByteIo> HostBus for Box<SerialMultibusBus<I>> {
    fn exchange(&mut self, frame: &[u8], timeout: Duration) -> Result<Vec<u8>, HostError> {
        (**self).exchange(frame, timeout)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::session::FlashSession;
    use bareboot_protocol::multibus::encode_envelope;
    use bareboot_protocol::{commands, encode_frame, responses};
    use std::vec::Vec;

    #[derive(Clone)]
    struct VirtualNode {
        uid: u64,
        state: u8,
        addr: u8,
        muted: bool,
    }

    /// In-memory segment: parses host envelopes and answers like real
    /// nodes (open-drain garbling on address collisions included).
    struct VirtualSegment {
        nodes: Vec<VirtualNode>,
        rx: Vec<u8>,
        tx_log: Vec<u8>,
        baud: u32,
        kata_response: Vec<u8>,
    }

    impl VirtualSegment {
        fn new(nodes: Vec<VirtualNode>) -> Self {
            // Default channel-1 answer: a bare ACK kata frame.
            let mut payload = vec![0u8; 20];
            bareboot_protocol::write_u32_le(&mut payload, 0, commands::CONNECT as u32);
            bareboot_protocol::write_u32_le(&mut payload, 4, 0x0001_0100);
            bareboot_protocol::write_u32_le(&mut payload, 8, 0x0800_4000);
            bareboot_protocol::write_u32_le(&mut payload, 12, 64);
            payload[16..20].copy_from_slice(b"virt");
            let mut resp = vec![0u8; 4 + payload.len() + 4];
            encode_frame(responses::ACK, &payload, &mut resp).unwrap();
            resp.truncate(4 + payload.len() + 4);
            let mut segment = Self {
                nodes,
                rx: Vec::new(),
                tx_log: Vec::new(),
                baud: 115_200,
                kata_response: Vec::new(),
            };
            segment.kata_response = {
                // Trim to the real frame length via scan.
                match bareboot_protocol::scan(&resp) {
                    bareboot_protocol::FrameParse::Complete { frame_len, .. } => {
                        resp[..frame_len].to_vec()
                    }
                    _ => resp,
                }
            };
            segment
        }

        fn push_envelope(&mut self, addr: u8, ctrl_byte: u8, payload: &[u8]) {
            let mut frame = vec![0u8; 6 + payload.len() + 2];
            let n = encode_envelope(addr, ctrl_byte, payload, &mut frame).unwrap();
            frame.truncate(n);
            self.rx.extend_from_slice(&frame);
        }

        fn handle(&mut self, addr: u8, ctrl_byte: u8, payload: &[u8]) {
            let channel = ctrl_channel(ctrl_byte);
            if channel == CHANNEL_CONTROL {
                let Some(&op) = payload.first() else { return };
                match op {
                    mc::DISC_UNMUTE => {
                        let mode = payload.get(1).copied().unwrap_or(0);
                        for node in &mut self.nodes {
                            if mode == 1 || node.addr == 0 {
                                node.muted = false;
                            }
                        }
                    }
                    mc::DISC_BRANCH => {
                        let Some((lo, hi)) = mc::parse_disc_branch(payload) else { return };
                        let matching: Vec<VirtualNode> = self
                            .nodes
                            .iter()
                            .filter(|n| !n.muted && n.uid >= lo && n.uid <= hi)
                            .cloned()
                            .collect();
                        if matching.len() == 1 {
                            let node = &matching[0];
                            let mut reply = [0u8; 16];
                            let n = mc::build_disc_branch_reply(node.uid, node.state, &mut reply)
                                .unwrap();
                            self.push_envelope(
                                node.addr,
                                ctrl(CHANNEL_CONTROL, true),
                                &reply[..n],
                            );
                        } else if matching.len() > 1 {
                            // Open-drain collision: garbled bytes (bad CRC).
                            let node = &matching[0];
                            let mut reply = [0u8; 16];
                            let n = mc::build_disc_branch_reply(node.uid, node.state, &mut reply)
                                .unwrap();
                            let mut frame = vec![0u8; 6 + n + 2];
                            let m = encode_envelope(
                                node.addr,
                                ctrl(CHANNEL_CONTROL, true),
                                &reply[..n],
                                &mut frame,
                            )
                            .unwrap();
                            frame.truncate(m);
                            let last = frame.len() - 1;
                            frame[last] ^= 0xFF;
                            self.rx.extend_from_slice(&frame);
                        }
                    }
                    mc::ASSIGN_ADDR => {
                        let Some((uid, new_addr, _persist)) = mc::parse_assign_addr(payload)
                        else {
                            return;
                        };
                        let mut assigned = false;
                        for node in &mut self.nodes {
                            if node.uid == uid {
                                node.addr = new_addr;
                                node.muted = true;
                                assigned = true;
                            }
                        }
                        if assigned {
                            let mut reply = [0u8; 16];
                            let n = mc::build_assign_addr_reply(uid, new_addr, 0, &mut reply)
                                .unwrap();
                            self.push_envelope(
                                new_addr,
                                ctrl(CHANNEL_CONTROL, true),
                                &reply[..n],
                            );
                        }
                    }
                    mc::SET_BAUD => {
                        if addr != bareboot_protocol::multibus::ADDR_BROADCAST {
                            let baud = mc::parse_set_baud(payload).unwrap_or(0);
                            let mut reply = [0u8; 8];
                            let n = mc::build_set_baud(baud, &mut reply).unwrap();
                            self.push_envelope(addr, ctrl(CHANNEL_CONTROL, true), &reply[..n]);
                        }
                    }
                    mc::PING => {
                        for node in &self.nodes.clone() {
                            if node.addr == addr {
                                let mut reply = [0u8; 16];
                                let n = mc::build_ping_reply(
                                    node.uid,
                                    node.state,
                                    node.addr,
                                    &mut reply,
                                )
                                .unwrap();
                                self.push_envelope(
                                    node.addr,
                                    ctrl(CHANNEL_CONTROL, true),
                                    &reply[..n],
                                );
                            }
                        }
                    }
                    _ => {}
                }
            } else if channel == CHANNEL_BAREBOOT {
                for node in &self.nodes.clone() {
                    if node.addr == addr && addr != bareboot_protocol::multibus::ADDR_BROADCAST {
                        let resp = self.kata_response.clone();
                        self.push_envelope(
                            node.addr,
                            ctrl(CHANNEL_BAREBOOT, true),
                            &resp,
                        );
                    }
                }
            }
        }
    }

    impl MultibusByteIo for VirtualSegment {
        fn write_all(&mut self, data: &[u8]) -> Result<(), HostError> {
            self.tx_log.extend_from_slice(data);
            let mut rest = data;
            loop {
                match scan_envelope(rest) {
                    EnvelopeParse::Complete {
                        frame_len,
                        addr,
                        ctrl: c,
                        payload_len,
                        payload_offset,
                    } => {
                        let payload = rest[payload_offset..payload_offset + payload_len].to_vec();
                        self.handle(addr, c, &payload);
                        rest = &rest[frame_len..];
                        if rest.is_empty() {
                            break;
                        }
                    }
                    EnvelopeParse::Invalid { drop } => {
                        let d = drop.max(1).min(rest.len());
                        rest = &rest[d..];
                        if rest.is_empty() {
                            break;
                        }
                    }
                    EnvelopeParse::NeedMore => break,
                }
            }
            Ok(())
        }

        fn read_available(&mut self, buf: &mut [u8]) -> Result<usize, HostError> {
            let n = self.rx.len().min(buf.len());
            buf[..n].copy_from_slice(&self.rx[..n]);
            self.rx.drain(..n);
            Ok(n)
        }

        fn set_baud(&mut self, baud: u32) -> Result<(), HostError> {
            self.baud = baud;
            Ok(())
        }
    }

    fn bus_with(nodes: Vec<VirtualNode>, addr: u8) -> SerialMultibusBus<VirtualSegment> {
        SerialMultibusBus::new(VirtualSegment::new(nodes), addr, 115_200)
            .with_discovery_window(Duration::from_micros(300))
    }

    fn node(uid: u64, addr: u8) -> VirtualNode {
        VirtualNode { uid, state: mc::NODE_STATE_BOOTLOADER, addr, muted: true }
    }

    #[test]
    fn scan_enumerates_segment_via_collision_bisect() {
        let mut bus = bus_with(
            vec![node(0x1111_2222_3333_4444, 0), node(0x5555_6666_7777_8888, 0), node(0x9999_AAAA_BBBB_CCCC, 0)],
            0,
        );
        let found = bus.scan_segment().unwrap();
        let mut uids: Vec<u64> = found.iter().map(|n| n.node_uid).collect();
        uids.sort_unstable();
        assert_eq!(
            uids,
            vec![0x1111_2222_3333_4444, 0x5555_6666_7777_8888, 0x9999_AAAA_BBBB_CCCC]
        );
        assert!(found.iter().all(|n| n.state == mc::NODE_STATE_BOOTLOADER));
    }

    #[test]
    fn probe_classifies_silence_reply_and_collision() {
        let mut bus = bus_with(vec![node(10, 0), node(20, 0)], 0);
        bus.scan_segment_mode(1).unwrap(); // unmute all (also enumerates)
        assert_eq!(bus.probe_branch(0, 5).unwrap(), ProbeOutcome::Silence);
        match bus.probe_branch(10, 10).unwrap() {
            ProbeOutcome::Reply(n) => assert_eq!(n.node_uid, 10),
            other => panic!("expected Reply, got {other:?}"),
        }
        assert_eq!(bus.probe_branch(0, 100).unwrap(), ProbeOutcome::Collision);
    }

    #[test]
    fn assign_ping_and_baud_raise_verify() {
        let mut bus = bus_with(vec![node(0xABCD, 0)], 0);
        let found = bus.scan_segment().unwrap();
        assert_eq!(found.len(), 1);
        let assigned = bus.assign_addr(0xABCD, 0x42, false).unwrap();
        assert_eq!(assigned.addr, Some(0x42));
        let verified = bus.raise_baud_and_verify(1_000_000, &[0x42]).unwrap();
        assert_eq!(verified[0].node_uid, 0xABCD);
        assert_eq!(bus.baud(), 1_000_000);
        assert_eq!(bus.io.baud, 1_000_000);
    }

    #[test]
    fn wrong_node_reply_is_refused_and_correct_node_connects() {
        // Node lives at 0x31; a session addressed to 0x30 must time out
        // without surfacing the foreign reply.
        let bus = bus_with(vec![node(0x777, 0x31)], 0x30);
        let mut session = FlashSession::new(bus);
        assert!(session.connect(1).is_err(), "wrong-node CONNECT must be refused");

        // Even if a reply addressed from the wrong node arrives, the
        // enveloped exchange must not surface it as our node's frame.
        let mut bus = bus_with(vec![node(0x777, 0x31)], 0x30);
        let foreign = bus.io.kata_response.clone();
        bus.io.push_envelope(0x31, ctrl(CHANNEL_BAREBOOT, true), &foreign);
        let probe = kata_connect_frame();
        assert!(bus.exchange(&probe, Duration::from_millis(60)).is_err());

        // Address the actual node: the existing flash engine runs over
        // the enveloped bus unchanged.
        let bus = bus_with(vec![node(0x777, 0x31)], 0x31);
        let mut session = FlashSession::new(bus);
        let info = session.connect(1).unwrap();
        assert_eq!(info.app_base, 0x0800_4000);
        assert_eq!(info.block_size, 64);
    }

    fn kata_connect_frame() -> Vec<u8> {
        let mut buf = vec![0u8; 16];
        let n = encode_frame(commands::CONNECT, &[], &mut buf).unwrap();
        buf.truncate(n);
        buf
    }

    #[test]
    fn joint_binding_by_uid() {
        let mut bus = bus_with(vec![node(0x1234, 0)], 0);
        bus.bind_joint(0x1234, "shoulder");
        assert_eq!(bus.joint_for_uid(0x1234), Some("shoulder"));
        assert_eq!(bus.uid_for_joint("shoulder"), Some(0x1234));
        assert_eq!(bus.uid_for_joint("elbow"), None);
    }
}
