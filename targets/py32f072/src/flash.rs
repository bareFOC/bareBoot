//! Minimal register-level PY32F072 flash driver implementing `bareboot_core::FlashTarget`.

use bareboot_arch_cortexm::CortexMArch;
use bareboot_core::{ArchBoot, CoreError, FlashTarget};
use core::ptr::{read_volatile, write_volatile};

pub const FLASH_BASE: u32 = 0x0800_0000;
pub const APP_BASE: u32 = 0x0800_5000; // bootloader 16K + commit sector 4K
pub const APP_END: u32 = 0x0801_C000; // 92 KiB app slot (last 16 KiB reserved: commit is before app, reserve after)
pub const RAM_BASE: u32 = 0x2000_0000;
pub const RAM_END: u32 = 0x2000_4000;
pub const MAILBOX_ADDR: usize = RAM_END as usize - 32;
/// Boot-loop guard record (top 48 B of SRAM reservation).
pub const GUARD_ADDR: usize = RAM_END as usize - 48;
pub const PY32F072_UID_BASE: usize = 0x1FFF_0E00;

/// PY32F072 flash program page = 128 bytes; sector erase = 4096 bytes.
pub const FLASH_PAGE_SIZE: usize = 128;
pub const FLASH_SECTOR_SIZE: usize = 4096;

/// PY32F072 Flash controller base (`0x4002_2000`).
const FLASH_REG_BASE: usize = 0x4002_2000;
const FLASH_KEYR: *mut u32 = (FLASH_REG_BASE + 0x08) as *mut u32;
const FLASH_SR: *mut u32 = (FLASH_REG_BASE + 0x10) as *mut u32;
const FLASH_CR: *mut u32 = (FLASH_REG_BASE + 0x14) as *mut u32;

const FLASH_KEY1: u32 = 0x4567_0123;
const FLASH_KEY2: u32 = 0xCDEF_89AB;
const FLASH_SR_BSY: u32 = 1 << 16;
const FLASH_CR_PG: u32 = 1 << 0;
const FLASH_CR_PER: u32 = 1 << 1;
const FLASH_CR_SER: u32 = 1 << 11;
const FLASH_CR_PGSTRT: u32 = 1 << 19;
const FLASH_CR_LOCK: u32 = 1 << 31;

/// PY32F072 `FlashTarget` implementation.
pub struct Py32FlashTarget;

impl Py32FlashTarget {
    pub const fn new() -> Self {
        Self
    }

    pub fn is_valid_app_range(addr: u32, len: usize) -> bool {
        if let Some(end) = addr.checked_add(len as u32) {
            addr >= APP_BASE && end <= APP_END
        } else {
            false
        }
    }

    unsafe fn unlock() {
        if (read_volatile(FLASH_CR) & FLASH_CR_LOCK) != 0 {
            write_volatile(FLASH_KEYR, FLASH_KEY1);
            write_volatile(FLASH_KEYR, FLASH_KEY2);
        }
    }

    unsafe fn lock() {
        let cr = read_volatile(FLASH_CR);
        write_volatile(FLASH_CR, cr | FLASH_CR_LOCK);
    }

    unsafe fn wait_busy() {
        while (read_volatile(FLASH_SR) & FLASH_SR_BSY) != 0 {
            core::hint::spin_loop();
        }
    }
}

impl Default for Py32FlashTarget {
    fn default() -> Self {
        Self::new()
    }
}

impl FlashTarget for Py32FlashTarget {
    fn page_size(&self) -> usize {
        FLASH_SECTOR_SIZE
    }

    fn app_base(&self) -> u32 {
        APP_BASE
    }

    fn erase_page(&mut self, addr: u32) -> Result<(), CoreError> {
        if !Self::is_valid_app_range(addr, FLASH_SECTOR_SIZE)
            || (addr as usize % FLASH_SECTOR_SIZE) != 0
        {
            return Err(CoreError::InvalidAddress);
        }
        #[cfg(target_arch = "arm")]
        unsafe {
            Self::wait_busy();
            Self::unlock();
            let cr = read_volatile(FLASH_CR);
            write_volatile(FLASH_CR, (cr & !FLASH_CR_PER) | FLASH_CR_SER);
            write_volatile(addr as *mut u32, 0xFFFF_FFFF);
            Self::wait_busy();
            write_volatile(FLASH_CR, read_volatile(FLASH_CR) & !FLASH_CR_SER);
            Self::lock();
        }
        Ok(())
    }

    fn write_page_bytes(&mut self, addr: u32, data: &[u8]) -> Result<(), CoreError> {
        if !Self::is_valid_app_range(addr, data.len()) || (addr & 3) != 0 {
            return Err(CoreError::InvalidAddress);
        }
        #[cfg(target_arch = "arm")]
        unsafe {
            Self::wait_busy();
            Self::unlock();
            for (chunk_idx, chunk) in data.chunks(FLASH_PAGE_SIZE).enumerate() {
                let base = addr + (chunk_idx * FLASH_PAGE_SIZE) as u32;
                let cr = read_volatile(FLASH_CR);
                write_volatile(FLASH_CR, cr | FLASH_CR_PG);
                for (w_idx, word) in chunk.chunks(4).enumerate() {
                    let mut buf = [0xFFu8; 4];
                    buf[..word.len()].copy_from_slice(word);
                    if w_idx + 1 == chunk.chunks(4).len() {
                        write_volatile(FLASH_CR, read_volatile(FLASH_CR) | FLASH_CR_PGSTRT);
                    }
                    write_volatile((base + (w_idx * 4) as u32) as *mut u32, u32::from_le_bytes(buf));
                }
                Self::wait_busy();
                write_volatile(FLASH_CR, read_volatile(FLASH_CR) & !FLASH_CR_PG);
            }
            Self::lock();
        }
        Ok(())
    }

    fn read_bytes(&mut self, addr: u32, out: &mut [u8]) -> Result<(), CoreError> {
        if !Self::is_valid_app_range(addr, out.len()) {
            return Err(CoreError::InvalidAddress);
        }
        #[cfg(target_arch = "arm")]
        for (i, b) in out.iter_mut().enumerate() {
            unsafe {
                *b = read_volatile((addr + i as u32) as *const u8);
            }
        }
        Ok(())
    }

    fn read_uid(&mut self, out: &mut [u8; 12]) {
        #[cfg(target_arch = "arm")]
        for (i, b) in out.iter_mut().enumerate() {
            unsafe {
                *b = read_volatile((PY32F072_UID_BASE + i) as *const u8);
            }
        }
        #[cfg(not(target_arch = "arm"))]
        out.fill(0);
    }

    unsafe fn boot_jump(app_entry: u32) -> ! {
        unsafe { CortexMArch::jump_to_app(app_entry) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py32f072_flash_bounds() {
        assert!(Py32FlashTarget::is_valid_app_range(APP_BASE, FLASH_SECTOR_SIZE));
        assert!(!Py32FlashTarget::is_valid_app_range(FLASH_BASE, FLASH_SECTOR_SIZE));
        assert!(!Py32FlashTarget::is_valid_app_range(APP_END, FLASH_SECTOR_SIZE));
    }
}
