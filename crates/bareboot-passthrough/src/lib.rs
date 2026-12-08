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
//! # Wire format (protocol v1.1)
//!
//! ```text
//! [0xA5][version][opcode][bus][node][hi][lo][len][payload ...][crc16]
//!    0     1        2      3    4    5   6    7      8..8+len   +2
//! ```
//!
//! Requests use `[hi, lo]` as a big-endian register pointer, except
//! `OP_RAW_READ` where it carries a big-endian 16-bit read length. Responses
//! use `hi` for the [`StatusCode`] and `lo` for flags. CRC-16/CCITT-FALSE is
//! appended little-endian.
//!
//! v1.1 refreshes the 500 ms watchdog on **any** valid command, so a host
//! no longer has to send `OP_ENTER` before every transaction. `OP_RAW_WRITE`
//! and `OP_RAW_READ` carry raw downstream bus bytes without the old
//! `0x0188` / `0xFFFF` register-pointer overloading.

#![no_std]

#[cfg(any(feature = "std", feature = "wasm"))]
extern crate std;

pub mod buses;
pub mod codec;
pub mod framer;
pub mod server;

pub use buses::{BusAccess, LocalControlTable};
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
