//! nRF52840 BareBoot platform library (USB CDC-ACM or UARTE0).
//!
//! Pure layout/GPREGRET helpers (`boot`, host-testable) plus the `BootPlatform`
//! wiring (`platform`, ARM-only) that `BootRunner` drives. The binary in
//! `src/main.rs` is a thin entry delegating to `platform::run`.
//!
//! Code-only verification: no nRF hardware was available when this target was
//! introduced; on-hardware bring-up is pending.

#![no_std]

#[cfg(all(feature = "usb", feature = "uart"))]
compile_error!("Enable at most one of `usb` or `uart` on bareboot-nrf52840.");

#[cfg(not(any(feature = "usb", feature = "uart")))]
compile_error!("Enable either `usb` (default) or `uart` on bareboot-nrf52840.");

#[cfg(test)]
extern crate std;

pub mod boot;

#[cfg(all(target_arch = "arm", feature = "usb"))]
#[path = "platform_usb.rs"]
pub mod platform;

#[cfg(all(target_arch = "arm", feature = "uart"))]
#[path = "platform_uart.rs"]
pub mod platform;

pub use boot::*;
