//! Pure boot-decision helpers for the RP2040 BareBoot target.

#![no_std]

#[cfg(test)]
extern crate std;

pub mod boot;
pub mod commit_state;

pub use boot::*;
