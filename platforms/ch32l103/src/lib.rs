//! CH32L103 BareBoot target library (QingKe V4C, RV32IMAC, 20 KiB RAM).
//!
//! Single parameterized crate covering all 6 package variants that share
//! the same CH32L103 silicon die:
//! - `ch32l103k8u6` (default — QFN32, 64 KiB Flash)
//! - `ch32l103c8t6` (LQFP48, 64 KiB Flash)
//! - `ch32l103g8r6` (QFN28, 64 KiB Flash)
//! - `ch32l103f8u6` (QFN20, 64 KiB Flash)
//! - `ch32l103f8p6` (TSSOP20, 64 KiB Flash)
//! - `ch32l103f7p6` (TSSOP20, 48 KiB Flash)
//!
//! Unified partition layout (`boot | commit | app | reserve`):
//! - Boot slot: 16 KiB (`0x0800_0000..0x0800_4000`), enforced by `memory.x`
//! - Commit journal: 4 KiB (`0x0800_4000..0x0800_5000`, 16 x 256 B pages)
//! - App slot: `0x0800_5000..APP_END` (`0x0800_B000` on 48 KiB `f7p6`,
//!   `0x0800_F000` on 64 KiB variants)
//! - Reserved tail: 4 KiB (`APP_END..FLASH_END`)

#![no_std]

#[cfg(test)]
extern crate std;

#[cfg(target_arch = "riscv32")]
pub mod platform;

#[cfg(all(target_arch = "riscv32", feature = "uart-multibus"))]
pub mod multibus;

/// Flash base of the CH32L103 family.
pub const FLASH_BASE: u32 = 0x0800_0000;
/// Total physical flash size (48 KiB on `ch32l103f7p6`, 64 KiB on all other variants).
#[cfg(feature = "ch32l103f7p6")]
pub const FLASH_END: u32 = 0x0800_C000;
/// Total physical flash size (64 KiB on `c8t6`/`k8u6`/`g8r6`/`f8u6`/`f8p6`).
#[cfg(not(feature = "ch32l103f7p6"))]
pub const FLASH_END: u32 = 0x0801_0000;

/// Bootloader slot size (16 KiB). Enforced by `memory.x` at link time.
pub const BOOT_SIZE: u32 = 0x4000;
/// Base of the boot slot.
pub const BOOT_BASE: u32 = FLASH_BASE;
/// Base of the core commit-journal sector (4 KiB = 16 x 256 B pages).
pub const COMMIT_BASE: u32 = BOOT_BASE + BOOT_SIZE;
/// Commit journal sector size.
pub const COMMIT_SIZE: u32 = 0x1000;
/// Application slot base (explicit `app_entry` addressing for RISC-V).
pub const APP_BASE: u32 = COMMIT_BASE + COMMIT_SIZE;
/// Reserved tail size (`APP_END..FLASH_END`): never written by the bootloader.
pub const RESERVE_SIZE: u32 = 0x1000;
/// End (exclusive) of the application slot.
pub const APP_END: u32 = FLASH_END - RESERVE_SIZE;

/// RAM base (20 KiB SRAM on all CH32L103 variants).
pub const RAM_BASE: u32 = 0x2000_0000;
/// Physical RAM end.
pub const RAM_END: u32 = 0x2000_5000;
/// Boot-loop guard slot: top-of-RAM reservation `RAM_END - 48` (standardized).
pub const GUARD_ADDR: usize = (RAM_END - 48) as usize;
/// Soft-reset mailbox slot: `RAM_END - 32` (standardized).
pub const MAILBOX_ADDR: u32 = RAM_END - 32;
/// Flash page erase/program granularity on CH32L103 (`ch32-hal/src/flash/l1.rs`).
pub const FLASH_PAGE_SIZE: usize = 256;
/// ESIG 96-bit factory UID base address (`ch32-hal/src/signature.rs`).
pub const ESIG_UID_ADDR: u32 = 0x1FFF_F7E8;

/// Short `mcu_type` identifier reported in `BootConfig` for the selected variant.
pub const MCU_TYPE: &[u8] = if cfg!(feature = "ch32l103f7p6") {
    b"ch32l103f7"
} else if cfg!(feature = "ch32l103c8t6") {
    b"ch32l103c8"
} else if cfg!(feature = "ch32l103g8r6") {
    b"ch32l103g8"
} else if cfg!(feature = "ch32l103f8u6") || cfg!(feature = "ch32l103f8p6") {
    b"ch32l103f8"
} else {
    b"ch32l103k8"
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_layout_is_contiguous_and_ordered() {
        assert_eq!(BOOT_BASE, FLASH_BASE);
        assert_eq!(COMMIT_BASE, BOOT_BASE + BOOT_SIZE);
        assert_eq!(APP_BASE, COMMIT_BASE + COMMIT_SIZE);
        assert!(APP_BASE < APP_END);
        assert_eq!(APP_END + RESERVE_SIZE, FLASH_END);
        assert_eq!(BOOT_SIZE % FLASH_PAGE_SIZE as u32, 0);
        assert_eq!(COMMIT_SIZE % FLASH_PAGE_SIZE as u32, 0);
        assert_eq!(APP_BASE % FLASH_PAGE_SIZE as u32, 0);
        assert_eq!(APP_END % FLASH_PAGE_SIZE as u32, 0);
    }

    #[test]
    fn ram_top_reservation() {
        assert_eq!(GUARD_ADDR as u32, RAM_END - 48);
        assert_eq!(MAILBOX_ADDR, RAM_END - 32);
        assert!(GUARD_ADDR < RAM_END as usize);
        assert_eq!(RAM_END - RAM_BASE, 20 * 1024);
    }
}
