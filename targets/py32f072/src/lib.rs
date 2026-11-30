//! Puya PY32F072 BareBoot library (host-testable layout + flash target).

#![no_std]

#[cfg(test)]
extern crate std;

pub mod flash;

pub use flash::{
    Py32FlashTarget, APP_BASE, APP_END, FLASH_BASE, FLASH_PAGE_SIZE, FLASH_SECTOR_SIZE,
    MAILBOX_ADDR, PY32F072_UID_BASE, RAM_BASE, RAM_END,
};
