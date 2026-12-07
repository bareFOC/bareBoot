//! nRF52840-UART BareBoot target library.
//!
//! Pure layout/GPREGRET helpers (`boot`, host-testable) plus the `BootPlatform`
//! wiring (`platform`, ARM-only) that `BootRunner` drives. The binary in
//! `src/main.rs` is a thin entry delegating to `platform::run`.
//!
//! Code-only verification: no nRF hardware was available when this target was
//! introduced; on-hardware bring-up is pending.

#![no_std]

#[cfg(test)]
extern crate std;

pub mod boot;

#[cfg(target_arch = "arm")]
pub mod platform;

pub use boot::*;
