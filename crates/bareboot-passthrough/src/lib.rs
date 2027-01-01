//! Neutral, cross-platform bus-passthrough protocol for BareBoot.
//!
//! The crate has **no** bareFOC dependencies: the `no_std` core owns the
//! symmetric wire codec, the device-side [`PassthroughServer`], the
//! allocation-free [`PassthroughFramer`] and the [`BusAccess`] seam. Host
//! transports are opt-in features:
//!
//! * `std` — byte-stream-generic [`PassthroughSession`] with `0xA5` resync and
//!   opcode-matched response draining.
//! * `serial` — cross-platform USB serial discovery / reconnect.
//! * `udp` — datagram stream on port 7779.
//! * `wasm` — async WebSerial adapter built on the same framer.
//!
//! # Wire format (protocol v2)
//!
//! ```text
//! [0xA5][version=0x02][opcode][bus][node][hi][lo][len_lo][len_hi][payload ...][crc16_le]
//!    0        1          2      3    4    5   6     7       8      9..9+len       +2
//! ```
//!
//! Requests use `[hi, lo]` as a big-endian register pointer, except
//! `OP_RAW_READ` where it carries a big-endian 16-bit read length. Responses
//! use `hi` for the [`StatusCode`] and `lo` for flags. CRC-16/CCITT-FALSE is
//! appended little-endian.
//!
//! Protocol v2 raises [`PT_MAX_PAYLOAD`] to 512 bytes with a 2-byte LE length
//! field, adds an explicit [`BusDescriptor`] manifest to `OP_GET_INFO`,
//! introduces `OP_DISCOVER` (`0x05`) for UDP auto-discovery,
//! `OP_SET_BUS_CONFIG` (`0x15`) for single-frame bus configuration, and
//! safety-gated host OTA opcodes (`0x40..=0x43`).

#![no_std]

#[cfg(any(feature = "std", feature = "wasm"))]
extern crate std;

pub mod buses;
pub mod codec;
pub mod framer;
pub mod server;

pub use buses::{
    strip_tx_echo, verify_and_strip_tx_echo, BusAccess, HostOtaPort, LocalControlTable,
    Rs485Turnaround,
};
pub use codec::*;
pub use framer::PassthroughFramer;
pub use server::{Mode, PassthroughServer, ServerError};

#[cfg(feature = "std")]
pub mod session;
#[cfg(feature = "std")]
pub mod stream;
#[cfg(feature = "serial")]
pub mod serial;
#[cfg(feature = "udp")]
pub mod udp;
#[cfg(feature = "wasm")]
pub mod webserial;

#[cfg(feature = "std")]
pub use session::{PassthroughSession, SessionError};
#[cfg(feature = "std")]
pub use stream::{DynStream, Stream};
