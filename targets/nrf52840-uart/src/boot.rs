//! Pure, host-testable nRF52840 layout + boot-decision helpers.
//!
//! Flash layout (universal `bareboot-partition` contract):
//!   bootloader:  0x0000_0000 .. 0x0000_8000  (32 KiB, eight 4 KiB NVMC pages)
//!   commit:      0x0000_8000 .. 0x0000_9000  (4 KiB journal sector)
//!   application: 0x0000_9000 .. 0x000F_E000
//!   NVM reserve: 0x000F_E000 .. 0x0010_0000  (8 KiB, never written by bareBoot)
//!
//! SRAM: guard at `RAM_END - 48`, mailbox at `RAM_END - 32`, legacy cookie at
//! `RAM_END - 8` (`0x2003_FFF8`).
//!
//! Boot decision (design.md §1): the application arms `GPREGRET = 0xB0`
//! (retained across `SCB::sys_reset()`) plus the SRAM cookies before reset;
//! the bootloader clears GPREGRET before jumping so an interrupted update
//! never loops back unless re-requested.

/// Bootloader slot base (also the flash/vector-table base; no SoftDevice).
pub const FLASH_BASE: u32 = 0x0000_0000;
/// Bootloader slot size (32 KiB).
pub const BOOTLOADER_SIZE: u32 = 32_768;
/// Commit-journal sector base (immediately above the bootloader).
pub const COMMIT_BASE: u32 = 0x0000_8000;
/// Commit-journal size (one NVMC page).
pub const COMMIT_SIZE: usize = 4_096;
/// Application slot base (link address / VTOR of the app).
pub const APP_BASE: u32 = 0x0000_9000;
/// Application slot end (exclusive); the top 8 KiB NVM reserve is excluded.
pub const APP_END: u32 = 0x000F_E000;
/// Physical flash end (1 MiB).
pub const FLASH_END: u32 = 0x0010_0000;
/// SRAM base.
pub const RAM_BASE: u32 = 0x2000_0000;
/// SRAM end (exclusive, 256 KiB).
pub const RAM_END: u32 = 0x2004_0000;
/// Boot-loop guard record address (`RAM_END - 48`).
pub const GUARD_ADDR: u32 = RAM_END - 48;
/// Soft-reset mailbox address (`RAM_END - 32`).
pub const MAILBOX_ADDR: u32 = RAM_END - 32;
/// Legacy top-of-SRAM cookie slot (`RAM_END - 8`).
pub const LEGACY_COOKIE_ADDR: u32 = RAM_END - 8;
/// NVMC page size (erase granularity and program alignment unit).
pub const FLASH_PAGE_SIZE: usize = 4_096;
/// `NRF_POWER->GPREGRET` register address.
pub const GPREGRET_ADDR: usize = 0x4000_051C;
/// GPREGRET magic requesting bootloader mode.
pub const BAREBOOT_GPREGRET_MAGIC: u8 = 0xB0;

/// Declarative partition input for this target (universal contract).
///
/// Test-only: `bareboot-partition` is a std (host/build-time) crate, so the
/// derivation cross-check lives in dev-dependencies rather than the
/// `no_std` firmware dependency graph.
#[cfg(test)]
pub fn memory_config() -> bareboot_partition::MemoryConfig {
    bareboot_partition::MemoryConfig {
        flash_base: FLASH_BASE,
        flash_size: FLASH_END - FLASH_BASE,
        sector_size: FLASH_PAGE_SIZE as u32,
        bootloader_size: BOOTLOADER_SIZE,
        reserve_size: FLASH_END - APP_END,
        ram_base: RAM_BASE,
        ram_size: RAM_END - RAM_BASE,
    }
}

/// True iff the retained GPREGRET byte requests bootloader mode.
pub const fn gpregret_requests_bootloader(gpregret: u8) -> bool {
    gpregret == BAREBOOT_GPREGRET_MAGIC
}

/// Combined boot decision: stay in bootloader mode when GPREGRET or either
/// SRAM cookie requests it, or when the application image does not validate.
pub fn should_enter_bootloader(
    gpregret: u8,
    mailbox_token: u64,
    legacy_token: u64,
    app_valid: bool,
) -> bool {
    gpregret_requests_bootloader(gpregret)
        || mailbox_token == bareboot_protocol::REQUEST_BOOTLOADER
        || legacy_token == bareboot_protocol::REQUEST_BOOTLOADER
        || !app_valid
}

/// Bounds check: `[addr, addr+len)` inside `[base, end)`.
pub fn is_valid_range(base: u32, end: u32, addr: u32, len: usize) -> bool {
    addr >= base && addr.checked_add(len as u32).map_or(false, |e| e <= end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_derivation_matches_constants() {
        let d = bareboot_partition::derive(&memory_config()).unwrap();
        assert_eq!(d.commit_base, COMMIT_BASE);
        assert_eq!(d.commit_size as usize, COMMIT_SIZE);
        assert_eq!(d.app_base, APP_BASE);
        assert_eq!(d.app_end, APP_END);
        assert_eq!(d.guard_addr, GUARD_ADDR);
        assert_eq!(d.mailbox_addr, MAILBOX_ADDR);
        assert_eq!(d.stack_top, GUARD_ADDR);
    }

    #[test]
    fn layout_constants() {
        assert_eq!(BOOTLOADER_SIZE, 32_768);
        assert_eq!(APP_BASE, FLASH_BASE + BOOTLOADER_SIZE + COMMIT_SIZE as u32);
        assert_eq!(APP_END, FLASH_END - 8_192);
        assert_eq!(MAILBOX_ADDR, 0x2003_FFE0);
        assert_eq!(GUARD_ADDR, 0x2003_FFD0);
        assert_eq!(LEGACY_COOKIE_ADDR, 0x2003_FFF8);
        assert_eq!(GPREGRET_ADDR, 0x4000_051C);
    }

    #[test]
    fn app_range_bounds() {
        assert!(is_valid_range(APP_BASE, APP_END, APP_BASE, FLASH_PAGE_SIZE));
        assert!(!is_valid_range(APP_BASE, APP_END, COMMIT_BASE, FLASH_PAGE_SIZE));
        assert!(!is_valid_range(APP_BASE, APP_END, APP_END, 1));
        assert!(is_valid_range(COMMIT_BASE, COMMIT_BASE + COMMIT_SIZE as u32, COMMIT_BASE, COMMIT_SIZE));
        assert!(!is_valid_range(APP_BASE, APP_END, APP_END - 2, 4));
    }

    #[test]
    fn gpregret_and_boot_decision() {
        assert!(gpregret_requests_bootloader(0xB0));
        assert!(!gpregret_requests_bootloader(0x00));
        assert!(!gpregret_requests_bootloader(0xFF));
        let req = bareboot_protocol::REQUEST_BOOTLOADER;
        assert!(!should_enter_bootloader(0, 0, 0, true));
        assert!(should_enter_bootloader(0xB0, 0, 0, true));
        assert!(should_enter_bootloader(0, req, 0, true));
        assert!(should_enter_bootloader(0, 0, req, true));
        assert!(should_enter_bootloader(0, 0, 0, false));
    }
}
