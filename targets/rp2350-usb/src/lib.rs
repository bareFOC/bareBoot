//! RP2350 BareBoot target library.
//!
//! Pure boot-decision helpers (`boot`, host-testable) plus the
//! `BootPlatform` wiring (`platform`, ARM-only) that `BootRunner` drives.
//! The firmware binary in `src/main.rs` is a thin entry delegating to
//! [`platform::run`] (it also carries the RP2350 bootrom `IMAGE_DEFINITION`
//! block, which must live in the binary's vector-table section).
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

pub use boot::*;
