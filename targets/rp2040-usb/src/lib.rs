//! RP2040 BareBoot target library.
//!
//! Pure boot-decision helpers (`boot`, host-testable) plus the
//! `BootPlatform` wiring (`platform`, ARM-only) that `BootRunner` drives,
//! and the UART Multibus transport HAL (`multibus`, feature
//! `uart-multibus`). The firmware binary in `src/main.rs` is a thin entry
//! delegating to [`platform::run`].
//!
//! The former RP-local `commit_state` codec module was removed by the
//! platform-unification migration: the core `MonotonicCommitJournal`
//! format in `bareboot-core` is authoritative (apps flashed by the old
//! codec decode as invalid and land in recovery for one reflash).

#![no_std]

#[cfg(test)]
extern crate std;

pub mod boot;

#[cfg(target_arch = "arm")]
pub mod platform;

#[cfg(all(target_arch = "arm", feature = "uart-multibus"))]
pub mod multibus;

pub use boot::*;
