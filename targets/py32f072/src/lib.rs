//! Puya PY32F072 BareBoot library (host-testable layout + flash target + BootPlatform).

#![no_std]

#[cfg(test)]
extern crate std;

pub mod flash;

#[cfg(target_arch = "arm")]
pub mod platform;

pub use flash::{
    Py32FlashTarget, APP_BASE, APP_END, FLASH_BASE, FLASH_PAGE_SIZE, FLASH_SECTOR_SIZE,
    MAILBOX_ADDR, GUARD_ADDR, PY32F072_UID_BASE, RAM_BASE, RAM_END,
};